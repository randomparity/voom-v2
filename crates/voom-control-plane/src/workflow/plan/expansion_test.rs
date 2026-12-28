use std::sync::Arc;

use serde_json::Value;
use time::OffsetDateTime;
use voom_core::OperationKind;
use voom_core::{FileLocationId, JobId, StorageRootId, SystemClock, TicketId, TicketOperation};
use voom_store::repo::execution::jobs::NewJob;
use voom_store::repo::execution::tickets::{NewTicket, Ticket};

use crate::ControlPlane;
use crate::workflow::execution::timing::EffectiveTiming;
use crate::workflow::plan::access_declaration::{TicketStorageSource, declare, destination_role};
use crate::workflow::plan::binding::{
    BranchContext, branch_context_with_probe_codec, render_default_payload,
    render_default_payload_with_fan_out,
};
use crate::workflow::plan::envelope;
use crate::workflow::plan::expansion::{
    ExpansionContext, branch_ids_from_paths, expand_backup_completion, expand_probe_completion,
    expand_quality_completion, expand_scanner_completion, expand_transform_completion,
    parent_destination_root, parent_storage_root, parent_storage_source,
};
use crate::workflow::plan::model::WorkflowPlan;
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
const SEED_ROOT: StorageRootId = StorageRootId(3);
const SEED_LOCATION: FileLocationId = FileLocationId(7);

#[tokio::test]
async fn scanner_completion_creates_only_probe_hash_identity() {
    let fixture = WorkflowExpansionFixture::new().await;
    // Probe children are envelope-bearing: each scanned file needs a real
    // rooted row for its dispatch envelope to resolve.
    let mut entries = Vec::new();
    for (index, branch_id) in ["file-000", "file-001", "file-002"].iter().enumerate() {
        let (_, location_id) = fixture.seed_rooted_source_named(branch_id).await;
        entries.push(scanner_entry(
            &format!("/library/{branch_id}.mkv"),
            4_200_000_000_u64 + u64::try_from(index).unwrap(),
            &format!("blake3:{branch_id}"),
            location_id,
        ));
    }
    let scanner = fixture.seed_scan_ticket(entries).await;

    let first = expand_scanner_completion(&fixture.ctx(), &scanner)
        .await
        .unwrap();
    let second = expand_scanner_completion(&fixture.ctx(), &scanner)
        .await
        .unwrap();

    assert_eq!(first.len(), 9);
    assert!(second.is_empty());
    assert!(first.iter().all(|ticket| {
        let payload = parse_workflow_payload(ticket);
        ["probe", "hash", "identity"].contains(&payload.node_id.as_str())
    }));
    let probe_000 = fixture.ticket("probe", "file-000").await;
    let probe_001 = fixture.ticket("probe", "file-001").await;
    let probe_002 = fixture.ticket("probe", "file-002").await;
    assert_eq!(probe_000.rendered_payload["codec"], "h265");
    assert_eq!(probe_001.rendered_payload["codec"], "h264");
    assert_eq!(probe_002.rendered_payload["codec"], "h265");
    assert_eq!(
        probe_000.source_file.as_ref().unwrap()["size_bytes"],
        serde_json::json!(4_200_000_000_u64)
    );
    assert!((25..=35).contains(&probe_001.timing.duration_ms));
    assert_ne!(probe_000.timing, probe_001.timing);
    fixture.assert_no_ticket("quality", "file-000").await;
    fixture.assert_ticket_count(10).await;
    fixture.assert_dependency_count(9).await;
}

#[tokio::test]
async fn probe_completion_creates_quality_after_probe_output_provides_codec() {
    let fixture = WorkflowExpansionFixture::new().await;
    let probe = fixture
        .seed_succeeded_ticket(
            "probe",
            "file-001",
            OperationKind::ProbeFile,
            serde_json::json!({"codec": "h264"}),
        )
        .await;

    let first = expand_probe_completion(&fixture.ctx(), "file-001", &probe)
        .await
        .unwrap();
    let second = expand_probe_completion(&fixture.ctx(), "file-001", &probe)
        .await
        .unwrap();

    assert_eq!(first.len(), 1);
    assert!(second.is_empty());
    let quality = parse_workflow_payload(&first[0]);
    assert_eq!(quality.node_id, "quality");
    assert_eq!(quality.branch_id, "file-001");
    assert_eq!(quality.rendered_payload["codec"], "h264");
    fixture.assert_ticket_count(2).await;
    fixture.assert_dependency_count(1).await;
}

#[tokio::test]
async fn probe_completion_requires_codec_result() {
    let fixture = WorkflowExpansionFixture::new().await;
    let probe = fixture
        .seed_succeeded_ticket(
            "probe",
            "file-001",
            OperationKind::ProbeFile,
            serde_json::json!({"hash": "sha256:missing-codec"}),
        )
        .await;

    let err = expand_probe_completion(&fixture.ctx(), "file-001", &probe)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("result field `codec`"));
    fixture.assert_no_ticket("quality", "file-001").await;
}

#[tokio::test]
async fn quality_completion_creates_exactly_selected_transform_based_on_needs_transcode() {
    let fixture = WorkflowExpansionFixture::new().await;
    fixture.point_default_staging_at_self().await;

    // Real rooted sources + snapshots: both children are envelope-bearing
    // now, so their inputs must resolve durably at creation time.
    let mut qualities = Vec::new();
    for (branch_id, needs_transcode) in [("file-000", true), ("file-001", false)] {
        let (version_id, location_id) = fixture.seed_rooted_source_named(branch_id).await;
        fixture.record_snapshot(version_id).await;
        qualities.push(
            fixture
                .seed_succeeded_ticket_in_branch(
                    "quality",
                    rooted_branch_context(branch_id, location_id, Some("h264")),
                    OperationKind::IdentifyMedia,
                    serde_json::json!({}),
                    serde_json::json!({ "needs_transcode": needs_transcode }),
                )
                .await,
        );
    }

    let transcode_first = expand_quality_completion(&fixture.ctx(), "file-000", &qualities[0])
        .await
        .unwrap();
    let transcode_second = expand_quality_completion(&fixture.ctx(), "file-000", &qualities[0])
        .await
        .unwrap();
    let remux_first = expand_quality_completion(&fixture.ctx(), "file-001", &qualities[1])
        .await
        .unwrap();
    let remux_second = expand_quality_completion(&fixture.ctx(), "file-001", &qualities[1])
        .await
        .unwrap();

    assert_eq!(node_ids(&transcode_first), vec!["transcode"]);
    assert!(transcode_second.is_empty());
    assert_eq!(node_ids(&remux_first), vec!["remux"]);
    assert!(remux_second.is_empty());
    fixture.assert_no_ticket("remux", "file-000").await;
    fixture.assert_no_ticket("transcode", "file-001").await;
    fixture.assert_ticket_count(4).await;
    fixture.assert_dependency_count(2).await;
}

#[tokio::test]
async fn transform_completion_creates_downstream_work_but_not_verify() {
    let fixture = WorkflowExpansionFixture::new().await;
    fixture.point_default_backup_at_self().await;
    // The commit and edit-tracks children stage their writes (ADR 0147), so the
    // transform's source root needs the staging default it rendered against.
    fixture.point_default_staging_at_self().await;
    // The transform ran on an agent and rendered an envelope whose planned
    // output is what the backup child copies (ADR 0075); without it the
    // backup child has no execution contract left.
    let transform = fixture
        .seed_succeeded_ticket_in_branch(
            "transcode",
            transform_branch("file-001"),
            OperationKind::TranscodeVideo,
            transform_parent_envelope("staged/file-001/file-001.mkv"),
            serde_json::json!({"output_path": "/staging/file-001.h265.mkv"}),
        )
        .await;

    let first = expand_transform_completion(&fixture.ctx(), "file-001", &transform)
        .await
        .unwrap();
    let second = expand_transform_completion(&fixture.ctx(), "file-001", &transform)
        .await
        .unwrap();

    assert_eq!(
        node_ids(&first),
        vec!["backup", "external-sync", "issue", "use-lease"]
    );
    assert!(second.is_empty());
    for ticket in &first {
        let payload = parse_workflow_payload(ticket);
        assert_eq!(
            payload.rendered_payload["path"],
            "/staging/file-001.h265.mkv"
        );
    }
    let issue = fixture.ticket("issue", "file-001").await;
    assert_eq!(issue.rendered_payload["reason"], "quality_regression");
    let external_sync = fixture.ticket("external-sync", "file-001").await;
    assert_eq!(external_sync.rendered_payload["system"], "plex");
    assert_eq!(external_sync.rendered_payload["action"], "refresh");
    let use_lease = fixture.ticket("use-lease", "file-001").await;
    assert_eq!(use_lease.rendered_payload["holder"], "manual");
    assert_eq!(use_lease.rendered_payload["reason"], "playback");
    fixture.assert_no_ticket("verify", "file-001").await;
    fixture.assert_ticket_count(5).await;
    fixture.assert_dependency_count(4).await;
}

#[tokio::test]
async fn transform_completion_accepts_typed_transcode_output_facts() {
    let fixture = WorkflowExpansionFixture::new().await;
    fixture.point_default_backup_at_self().await;
    fixture.point_default_staging_at_self().await;
    let transform = fixture
        .seed_succeeded_ticket_in_branch(
            "transcode",
            transform_branch("file-001"),
            OperationKind::TranscodeVideo,
            transform_parent_envelope("staged/file-001/file-001.mkv"),
            serde_json::json!({
                "output": {
                    "local_file_key": "/tmp/voom/transcode/file-001.hevc.mkv"
                }
            }),
        )
        .await;

    let created = expand_transform_completion(&fixture.ctx(), "file-001", &transform)
        .await
        .unwrap();

    assert_eq!(
        node_ids(&created),
        vec!["backup", "external-sync", "issue", "use-lease"]
    );
    let backup = fixture.ticket("backup", "file-001").await;
    assert_eq!(
        backup.rendered_payload["path"],
        "/tmp/voom/transcode/file-001.hevc.mkv"
    );
}

#[tokio::test]
async fn backup_completion_creates_verify_after_local_backup_id_exists() {
    let fixture = WorkflowExpansionFixture::new().await;
    // The backup ran on an agent: its envelope records the staged output and
    // its released result carries the observed facts the verify child pins.
    let backup = fixture
        .seed_succeeded_ticket_in_branch(
            "backup",
            branch_for_seed("file-001", OperationKind::BackUpFile),
            OperationKind::BackUpFile,
            serde_json::json!({
                "media_dispatch": {
                    "operation": "back_up_file",
                    "destination": {
                        "storage_root_id": voom_store::test_support::TEST_STORAGE_ROOT_ID.0,
                        "provider_relative_locator": "file-001/file-001.mkv",
                        "overwrite": false,
                    },
                }
            }),
            serde_json::json!({
                "local_backup_id": "backup-local-001",
                "agent_observed": {
                    "outputs": [{
                        "facts": {"size_bytes": 99_u64, "content_hash": "blake3:copy"},
                    }]
                },
            }),
        )
        .await;
    let first = expand_backup_completion(&fixture.ctx(), "file-001", &backup)
        .await
        .unwrap();
    let second = expand_backup_completion(&fixture.ctx(), "file-001", &backup)
        .await
        .unwrap();

    assert_eq!(node_ids(&first), vec!["verify"]);
    assert!(second.is_empty());
    let verify = fixture.ticket("verify", "file-001").await;
    assert_eq!(verify.rendered_payload["path"], "backup-local-001");
    fixture.assert_ticket_count(2).await;
    fixture.assert_dependency_count(1).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one durable chain reads better than three fragment fixtures"
)]
async fn transform_and_backup_children_render_dispatch_envelopes_from_parent_handles() {
    let fixture = WorkflowExpansionFixture::new().await;
    fixture.point_default_staging_at_self().await;
    fixture.point_default_backup_at_self().await;

    // The transform ran on an agent: its payload carries the remux envelope
    // whose planned output is what the backup child must copy.
    let output_locator = "file-001/file-001.mkv";
    let transform = fixture
        .seed_succeeded_ticket_in_branch(
            "transcode",
            BranchContext {
                branch_id: "file-001".to_owned(),
                path: "/agent-tmp/staging/file-001/file-001.mkv".to_owned(),
                probe_codec: None,
                source_file: Some(source_file_for_branch("file-001")),
                storage_source: Some(TicketStorageSource::Location {
                    storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                    file_location_id: SEED_LOCATION,
                }),
            },
            OperationKind::TranscodeVideo,
            serde_json::json!({
                "media_dispatch": {
                    "operation": "remux",
                    "schema": voom_core::PROTOCOL_VERSION,
                    "source": {
                        "storage_root_id": voom_store::test_support::TEST_STORAGE_ROOT_ID.0,
                        "provider_relative_locator": "library/source.mkv",
                    },
                    "expected": {
                        "size_bytes": 4_200_000_000_u64,
                        "content_hash": "blake3:file-001",
                    },
                    "output_container": "mkv",
                    "output": {
                        "storage_root_id": voom_store::test_support::TEST_STORAGE_ROOT_ID.0,
                        "provider_relative_locator": output_locator,
                        "overwrite": false,
                    },
                    "selection": {},
                }
            }),
            serde_json::json!({
                "output_path": "/agent-tmp/staging/file-001/file-001.mkv"
            }),
        )
        .await;

    expand_transform_completion(&fixture.ctx(), "file-001", &transform)
        .await
        .unwrap();

    let backup = fixture.ticket("backup", "file-001").await;
    let Some(dispatch) = backup.rendered_payload.get("media_dispatch") else {
        panic!("backup child of an envelope-backed transform must carry media_dispatch");
    };
    let decoded = voom_worker_protocol::decode_media_dispatch(dispatch).unwrap();
    let destination_locator = match &decoded {
        voom_worker_protocol::MediaDispatch::BackUpFile(backup) => {
            assert_eq!(
                backup.source.storage_root_id,
                voom_store::test_support::TEST_STORAGE_ROOT_ID
            );
            assert_eq!(
                backup.source.provider_relative_locator.as_str(),
                output_locator
            );
            assert_eq!(
                backup.destination.provider_relative_locator.as_str(),
                format!("{}/backup/file-001/file-001.mkv", fixture.ctx().workflow_id)
            );
            backup.destination.provider_relative_locator.clone()
        }
        other => panic!("unexpected dispatch envelope: {other:?}"),
    };

    // The backup completed on the agent; its released result carries the
    // observed output facts the verify child pins as expectations.
    let backup_ticket = fixture
        .seed_succeeded_ticket_in_branch(
            "backup",
            BranchContext {
                branch_id: "file-001".to_owned(),
                path: "backup-local-001".to_owned(),
                probe_codec: None,
                source_file: Some(source_file_for_branch("file-001")),
                storage_source: Some(TicketStorageSource::Root {
                    storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                }),
            },
            OperationKind::BackUpFile,
            serde_json::json!({
                "media_dispatch": {
                    "operation": "back_up_file",
                    "schema": voom_core::PROTOCOL_VERSION,
                    "source": {
                        "storage_root_id": voom_store::test_support::TEST_STORAGE_ROOT_ID.0,
                        "provider_relative_locator": output_locator,
                    },
                    "destination": {
                        "storage_root_id": voom_store::test_support::TEST_STORAGE_ROOT_ID.0,
                        "provider_relative_locator": destination_locator.as_str(),
                        "overwrite": false,
                    },
                }
            }),
            serde_json::json!({
                "local_backup_id": "backup-local-001",
                "agent_observed": {
                    "outputs": [{
                        "provider_relative_locator": destination_locator.as_str(),
                        "facts": {"size_bytes": 99_u64, "content_hash": "blake3:copy"},
                    }]
                },
            }),
        )
        .await;

    expand_backup_completion(&fixture.ctx(), "file-001", &backup_ticket)
        .await
        .unwrap();

    let verify = fixture.ticket("verify", "file-001").await;
    let Some(dispatch) = verify.rendered_payload.get("media_dispatch") else {
        panic!("verify child of an envelope-backed backup must carry media_dispatch");
    };
    match voom_worker_protocol::decode_media_dispatch(dispatch).unwrap() {
        voom_worker_protocol::MediaDispatch::VerifyArtifact(verify) => {
            assert_eq!(
                verify.target.provider_relative_locator.as_str(),
                destination_locator.as_str()
            );
            assert_eq!(verify.expected.size_bytes, 99);
            assert_eq!(verify.expected.content_hash, "blake3:copy");
        }
        other => panic!("unexpected dispatch envelope: {other:?}"),
    }
}
#[tokio::test]
async fn expansion_promotes_existing_pending_ticket_after_restart() {
    let fixture = WorkflowExpansionFixture::new().await;
    let probe = fixture
        .seed_succeeded_ticket(
            "probe",
            "file-001",
            OperationKind::ProbeFile,
            serde_json::json!({"codec": "h264"}),
        )
        .await;
    let quality = fixture
        .seed_pending_ticket("quality", "file-001", OperationKind::IdentifyMedia)
        .await;
    fixture.add_dependency(quality.id, probe.id).await;

    let created = expand_probe_completion(&fixture.ctx(), "file-001", &probe)
        .await
        .unwrap();

    assert!(created.is_empty());
    let quality = fixture.find_ticket("quality", "file-001").await.unwrap();
    assert_eq!(
        quality.state,
        voom_store::repo::execution::tickets::TicketState::Ready
    );
    fixture.assert_ticket_count(2).await;
    fixture.assert_dependency_count(1).await;
}

#[tokio::test]
async fn quality_completion_remux_child_renders_dispatch_envelope() {
    let fixture = WorkflowExpansionFixture::new().await;
    let (version_id, location_id) = fixture.seed_rooted_source().await;
    fixture.record_snapshot(version_id).await;
    fixture.point_default_staging_at_self().await;

    // The quality ticket's storage source names the real rooted location,
    // which is what makes the remux child's inputs fully derivable.
    let branch = BranchContext {
        branch_id: "file-001".to_owned(),
        path: "/library/file-001.mkv".to_owned(),
        probe_codec: Some("h264".to_owned()),
        source_file: Some(source_file_for_branch("file-001")),
        storage_source: Some(TicketStorageSource::Location {
            storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
            file_location_id: location_id,
        }),
    };
    let quality = fixture
        .seed_succeeded_ticket_in_branch(
            "quality",
            branch,
            OperationKind::IdentifyMedia,
            serde_json::json!({}),
            serde_json::json!({"needs_transcode": false}),
        )
        .await;

    expand_quality_completion(&fixture.ctx(), "file-001", &quality)
        .await
        .unwrap();

    let remux = fixture.ticket("remux", "file-001").await;
    let Some(dispatch) = remux.rendered_payload.get("media_dispatch") else {
        panic!(
            "remux child with live rooted source, snapshot, and staging default must carry \
             media_dispatch"
        );
    };
    let decoded = voom_worker_protocol::decode_media_dispatch(dispatch).unwrap();
    match decoded {
        voom_worker_protocol::MediaDispatch::Remux(remux) => {
            assert_eq!(
                remux.source.storage_root_id,
                voom_store::test_support::TEST_STORAGE_ROOT_ID
            );
            assert_eq!(
                remux.output.storage_root_id,
                voom_store::test_support::TEST_STORAGE_ROOT_ID
            );
            assert_eq!(
                remux.output.provider_relative_locator.as_str(),
                format!(
                    "{}/remux/file-001/file-001.remux.mkv",
                    fixture.ctx().workflow_id
                )
            );
            assert!(!remux.selection.default_streams.is_empty());
        }
        other => panic!("unexpected dispatch envelope: {other:?}"),
    }
}

#[tokio::test]
async fn remux_child_declares_write_on_the_staging_root_its_envelope_writes() {
    // #484: staging is a second root, so a declaration naming the source root
    // for its write would claim a root the ticket never writes.
    let fixture = WorkflowExpansionFixture::new().await;
    let (version_id, location_id) = fixture.seed_rooted_source().await;
    fixture.record_snapshot(version_id).await;
    let staging = fixture
        .point_default_at_second_root("default_staging_root_id")
        .await;
    let source_root = voom_store::test_support::TEST_STORAGE_ROOT_ID;
    let branch = BranchContext {
        branch_id: "file-001".to_owned(),
        path: "/library/file-001.mkv".to_owned(),
        probe_codec: Some("h264".to_owned()),
        source_file: Some(source_file_for_branch("file-001")),
        storage_source: Some(TicketStorageSource::Location {
            storage_root_id: source_root,
            file_location_id: location_id,
        }),
    };
    let quality = fixture
        .seed_succeeded_ticket_in_branch(
            "quality",
            branch,
            OperationKind::IdentifyMedia,
            serde_json::json!({}),
            serde_json::json!({"needs_transcode": false}),
        )
        .await;

    expand_quality_completion(&fixture.ctx(), "file-001", &quality)
        .await
        .unwrap();

    let remux = fixture.ticket("remux", "file-001").await;
    let resolved = envelope::destination_root(
        &fixture.cp,
        crate::workflow::plan::binding::media_dispatch::DestinationRole::Staging,
        source_root,
    )
    .await
    .unwrap();
    assert_eq!(resolved, staging, "the resolver and this fixture agree");
    assert_eq!(
        remux.declared_artifact_access.unwrap().entries(),
        [
            voom_core::ArtifactAccessEntry {
                target: voom_core::ArtifactAccessTarget::StorageRoot(
                    voom_core::StorageRootAccess {
                        storage_root_id: staging,
                    }
                ),
                rights: vec![voom_core::ArtifactAccessRight::Write],
            },
            voom_core::ArtifactAccessEntry {
                target: voom_core::ArtifactAccessTarget::FileLocation(
                    voom_core::FileLocationAccess {
                        storage_root_id: source_root,
                        file_location_id: location_id,
                    }
                ),
                rights: vec![voom_core::ArtifactAccessRight::Read],
            },
        ]
    );
    assert_eq!(
        remux.rendered_payload["destination_storage_root_id"],
        serde_json::json!(staging.0)
    );
    match voom_worker_protocol::decode_media_dispatch(&remux.rendered_payload["media_dispatch"])
        .unwrap()
    {
        voom_worker_protocol::MediaDispatch::Remux(dispatch) => {
            assert_eq!(dispatch.output.storage_root_id, staging);
            assert_eq!(dispatch.source.storage_root_id, source_root);
        }
        other => panic!("unexpected dispatch envelope: {other:?}"),
    }
}

#[tokio::test]
async fn transform_backup_child_declares_write_on_the_backup_root_its_envelope_writes() {
    let fixture = WorkflowExpansionFixture::new().await;
    fixture.point_default_staging_at_self().await;
    let backup_root = fixture
        .point_default_at_second_root("default_backup_root_id")
        .await;
    let transform = fixture
        .seed_succeeded_ticket_in_branch(
            "transcode",
            transform_branch("file-001"),
            OperationKind::TranscodeVideo,
            transform_parent_envelope("staged/file-001/file-001.mkv"),
            serde_json::json!({"output_path": "/staging/file-001.h265.mkv"}),
        )
        .await;

    expand_transform_completion(&fixture.ctx(), "file-001", &transform)
        .await
        .unwrap();

    let backup = fixture.ticket("backup", "file-001").await;
    let declaration = backup.declared_artifact_access.unwrap();
    let write_roots: Vec<_> = declaration
        .entries()
        .iter()
        .filter(|entry| {
            entry
                .rights
                .contains(&voom_core::ArtifactAccessRight::Write)
        })
        .map(|entry| entry.target.storage_root_id())
        .collect();
    assert_eq!(write_roots, vec![backup_root]);
    assert_eq!(
        envelope::parent_envelope_output(&backup.rendered_payload).map(|(root, _)| root),
        Some(backup_root),
        "the envelope writes where the declaration says"
    );
}

/// The roots a declaration reads.
fn read_roots(declaration: &voom_core::ArtifactAccessDeclaration) -> Vec<StorageRootId> {
    declaration
        .entries()
        .iter()
        .filter(|entry| entry.rights.contains(&voom_core::ArtifactAccessRight::Read))
        .map(|entry| entry.target.storage_root_id())
        .collect()
}

#[tokio::test]
async fn transform_children_declare_their_read_on_the_staged_output_root() {
    // #968: the children read the transform's staged output, which lives in the
    // staging root, not the source root the transform itself read.
    let fixture = WorkflowExpansionFixture::new().await;
    let staging = fixture
        .point_default_at_second_root("default_staging_root_id")
        .await;
    sqlx::query("UPDATE library_roots SET default_backup_root_id = ? WHERE id = ?")
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .bind(i64::try_from(staging.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();
    let transform = fixture
        .seed_succeeded_ticket_in_branch(
            "transcode",
            transform_branch("file-001"),
            OperationKind::TranscodeVideo,
            transform_parent_envelope_on(staging, "staged/file-001/file-001.mkv"),
            serde_json::json!({"output_path": "/staging/file-001.h265.mkv"}),
        )
        .await;

    expand_transform_completion(&fixture.ctx(), "file-001", &transform)
        .await
        .unwrap();

    for node_id in ["backup", "external-sync", "issue", "use-lease"] {
        let child = fixture.ticket(node_id, "file-001").await;
        assert_eq!(
            child.rendered_payload["source_storage_root_id"],
            serde_json::json!(staging.0),
            "{node_id} reads the staged output"
        );
    }
    let backup = fixture.ticket("backup", "file-001").await;
    assert_eq!(
        read_roots(&backup.declared_artifact_access.unwrap()),
        vec![staging],
        "the declaration reads the root its envelope copies from"
    );
}

#[tokio::test]
async fn backup_verify_child_declares_its_read_on_the_backup_root() {
    // #968: verify reads the backup artifact, which lives in the backup root,
    // not the source root the backup itself read.
    let fixture = WorkflowExpansionFixture::new().await;
    let backup_root = fixture
        .point_default_at_second_root("default_backup_root_id")
        .await;
    let backup = fixture
        .seed_succeeded_ticket_in_branch(
            "backup",
            branch_for_seed("file-001", OperationKind::BackUpFile),
            OperationKind::BackUpFile,
            serde_json::json!({
                "media_dispatch": {
                    "operation": "back_up_file",
                    "destination": {
                        "storage_root_id": backup_root.0,
                        "provider_relative_locator": "file-001/file-001.mkv",
                        "overwrite": false,
                    },
                }
            }),
            serde_json::json!({
                "local_backup_id": "backup-local-001",
                "agent_observed": {
                    "outputs": [{
                        "facts": {"size_bytes": 99_u64, "content_hash": "blake3:copy"},
                    }]
                },
            }),
        )
        .await;

    expand_backup_completion(&fixture.ctx(), "file-001", &backup)
        .await
        .unwrap();

    let verify = fixture.ticket("verify", "file-001").await;
    assert_eq!(
        read_roots(&verify.declared_artifact_access.unwrap()),
        vec![backup_root]
    );
}

#[tokio::test]
async fn expansion_rejects_pre_existing_duplicate_workflow_tickets() {
    let fixture = WorkflowExpansionFixture::new().await;
    let probe = fixture
        .seed_succeeded_ticket(
            "probe",
            "file-001",
            OperationKind::ProbeFile,
            serde_json::json!({"codec": "h264"}),
        )
        .await;
    fixture
        .seed_pending_ticket("quality", "file-001", OperationKind::IdentifyMedia)
        .await;
    fixture
        .seed_pending_ticket("quality", "file-001", OperationKind::IdentifyMedia)
        .await;

    let err = expand_probe_completion(&fixture.ctx(), "file-001", &probe)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("duplicate workflow tickets"));
}

#[tokio::test]
async fn scanner_completion_dedupes_duplicate_file_outputs() {
    let fixture = WorkflowExpansionFixture::new().await;
    let (_, loc_000) = fixture.seed_rooted_source_named("file-000").await;
    let (_, loc_001) = fixture.seed_rooted_source_named("file-001").await;
    let entry = |path: &str, hash: &str, location_id: FileLocationId| {
        scanner_entry(path, 4_200_000_000_u64, hash, location_id)
    };
    let scanner = fixture
        .seed_scan_ticket(vec![
            entry("/library/file-000.mkv", "blake3:file-000", loc_000),
            // A duplicate report of the same file must not double-fan-out.
            entry("/library/file-000.mkv", "blake3:file-000", loc_000),
            entry("/library/file-001.mkv", "blake3:file-001", loc_001),
        ])
        .await;

    let created = expand_scanner_completion(&fixture.ctx(), &scanner)
        .await
        .unwrap();

    assert_eq!(created.len(), 6);
    fixture.assert_ticket_count(7).await;
    fixture.assert_dependency_count(6).await;
}

#[tokio::test]
async fn scanner_completion_disambiguates_branch_id_path_collisions() {
    let fixture = WorkflowExpansionFixture::new().await;
    let (_, loc_library) = fixture.seed_rooted_source_named("file-000").await;
    let (_, loc_other) = fixture
        .seed_rooted_source_at("/other/file-000.mp4", "blake3:file-000-mp4", 4_200_000_000)
        .await;
    let scanner = fixture
        .seed_scan_ticket(vec![
            scanner_entry(
                "/library/file-000.mkv",
                4_200_000_000_u64,
                "blake3:file-000",
                loc_library,
            ),
            scanner_entry(
                "/other/file-000.mp4",
                4_200_000_000_u64,
                "blake3:file-000-mp4",
                loc_other,
            ),
        ])
        .await;

    let created = expand_scanner_completion(&fixture.ctx(), &scanner)
        .await
        .unwrap();
    assert_eq!(created.len(), 6);
    assert!(
        fixture
            .find_ticket("probe", "library/file-000.mkv")
            .await
            .is_some()
    );
    assert!(
        fixture
            .find_ticket("probe", "other/file-000.mp4")
            .await
            .is_some()
    );
    fixture.assert_ticket_count(7).await;
    fixture.assert_dependency_count(6).await;
}

#[test]
fn colliding_branch_ids_keep_full_relative_file_names() {
    let paths = vec![
        "/library/movie.mkv".to_owned(),
        "/library/movie.mp4".to_owned(),
    ];

    let branch_ids = branch_ids_from_paths(&paths).unwrap();

    assert_eq!(branch_ids, vec!["movie.mkv", "movie.mp4"]);
}

struct WorkflowExpansionFixture {
    cp: ControlPlane,
    _tmp: voom_test_support::TempDatabase,
    plan: WorkflowPlan,
    workflow_id: String,
    plan_id: String,
    job_id: JobId,
    now: OffsetDateTime,
}

impl WorkflowExpansionFixture {
    async fn new() -> Self {
        let tmp = voom_test_support::TempDatabase::new().unwrap();
        let url = format!("sqlite://{}", tmp.path().display());
        let _ = voom_store::init(&url).await.unwrap();
        let pool = voom_store::connect(&url).await.unwrap();
        let cp = ControlPlane::open_with_pool(pool.into(), Arc::new(SystemClock))
            .await
            .unwrap();
        let now = T0;
        let job = cp
            .open_job(NewJob {
                kind: "synthetic.workflow".to_owned(),
                priority: 0,
                created_at: now,
            })
            .await
            .unwrap();
        let plan = WorkflowPlan::default_ci(SEED_LOCATION);
        Self {
            cp,
            _tmp: tmp,
            plan_id: plan.id.clone(),
            plan,
            workflow_id: "workflow-test".to_owned(),
            job_id: job.id,
            now,
        }
    }

    fn ctx(&self) -> ExpansionContext<'_> {
        ExpansionContext::new(
            &self.cp,
            &self.plan,
            &self.workflow_id,
            &self.plan_id,
            self.job_id,
            self.now,
        )
    }

    async fn seed_succeeded_ticket(
        &self,
        node_id: &str,
        branch_id: &str,
        operation: OperationKind,
        result: Value,
    ) -> Ticket {
        let branch = branch_for_seed(branch_id, operation);
        self.seed_succeeded_ticket_in_branch(
            node_id,
            branch,
            operation,
            serde_json::json!({}),
            result,
        )
        .await
    }

    /// Seeds a succeeded ticket whose rendered payload carries `rendered_extra`
    /// merged in on top of the defaults (e.g. an agent-written envelope).
    async fn seed_succeeded_ticket_in_branch(
        &self,
        node_id: &str,
        branch: BranchContext,
        operation: OperationKind,
        rendered_extra: Value,
        result: Value,
    ) -> Ticket {
        let branch_id = branch.branch_id.clone();
        let mut rendered_payload = if operation == OperationKind::ScanLibrary {
            render_default_payload_with_fan_out(operation, &branch, timing(), 3).unwrap()
        } else {
            render_default_payload(operation, &branch, timing()).unwrap()
        };
        if let (Some(extra), Some(base)) =
            (rendered_extra.as_object(), rendered_payload.as_object_mut())
        {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        let declared_artifact_access = seed_declaration(operation, &branch, &mut rendered_payload);
        let payload = WorkflowTicketPayload {
            workflow_id: self.workflow_id.clone(),
            plan_id: self.plan_id.clone(),
            node_id: node_id.to_owned(),
            branch_id,
            operation,
            rendered_payload,
            timing: timing(),
            source_file: branch.source_file.clone(),
            declared_artifact_access,
        }
        .to_ticket_payload()
        .unwrap();
        let ticket = self
            .cp
            .create_ticket(NewTicket {
                job_id: Some(self.job_id),
                kind: ticket_kind(operation),
                priority: 0,
                payload,
                max_attempts: 1,
                created_at: self.now,
            })
            .await
            .unwrap();
        set_ticket_succeeded(&self.cp, ticket.id, result, self.now).await;
        self.cp.tickets().get(ticket.id).await.unwrap().unwrap()
    }

    async fn seed_pending_ticket(
        &self,
        node_id: &str,
        branch_id: &str,
        operation: OperationKind,
    ) -> Ticket {
        let branch = branch_for_seed(branch_id, operation);
        let mut rendered_payload = render_default_payload(operation, &branch, timing()).unwrap();
        let declared_artifact_access = seed_declaration(operation, &branch, &mut rendered_payload);
        let payload = WorkflowTicketPayload {
            workflow_id: self.workflow_id.clone(),
            plan_id: self.plan_id.clone(),
            node_id: node_id.to_owned(),
            branch_id: branch_id.to_owned(),
            operation,
            rendered_payload,
            timing: timing(),
            source_file: Some(source_file_for_branch(branch_id)),
            declared_artifact_access,
        }
        .to_ticket_payload()
        .unwrap();
        self.cp
            .create_ticket(NewTicket {
                job_id: Some(self.job_id),
                kind: ticket_kind(operation),
                priority: 0,
                payload,
                max_attempts: 1,
                created_at: self.now,
            })
            .await
            .unwrap()
    }

    async fn add_dependency(&self, ticket_id: TicketId, depends_on: TicketId) {
        self.cp
            .tickets()
            .add_dependency(ticket_id, depends_on)
            .await
            .unwrap();
    }

    /// Seed a real discovered file on the shared test storage root and return
    /// its version + location ids.
    async fn seed_rooted_source(&self) -> (voom_core::FileVersionId, voom_core::FileLocationId) {
        self.seed_rooted_source_named("file-001").await
    }

    /// [`Self::seed_rooted_source`] under the canonical `/library/{branch}.mkv`
    /// locator with a branch-distinct content hash, so several seeded files can
    /// coexist without aliasing.
    async fn seed_rooted_source_named(
        &self,
        branch_id: &str,
    ) -> (voom_core::FileVersionId, voom_core::FileLocationId) {
        self.seed_rooted_source_at(
            &format!("/library/{branch_id}.mkv"),
            &format!("blake3:{branch_id}"),
            4_200_000_000,
        )
        .await
    }

    /// Seed a discovered file at an explicit relative locator, returning its
    /// version + location ids. Every byte-touching child envelope resolves its
    /// source through this row, so fixtures that fan out over several files
    /// seed one per scanned path.
    async fn seed_rooted_source_at(
        &self,
        provider_relative_locator: &str,
        content_hash: &str,
        size_bytes: u64,
    ) -> (voom_core::FileVersionId, voom_core::FileLocationId) {
        use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome};

        let outcome = self
            .cp
            .record_discovered_file(
                DiscoveredFile {
                    storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
                    provider_relative_locator: voom_store::test_support::test_relative_locator(
                        provider_relative_locator,
                    ),
                    content_hash: content_hash.to_owned(),
                    size_bytes,
                    observed_at: T0,
                    proof: None,
                },
                None,
            )
            .await
            .unwrap();
        match outcome {
            IngestOutcome::NewFileAsset {
                file_version_id,
                file_location_id,
                ..
            } => (file_version_id, file_location_id),
            IngestOutcome::AliasAttached { .. } => panic!("seed must create a new file asset"),
        }
    }

    async fn record_snapshot(&self, file_version_id: voom_core::FileVersionId) {
        self.cp
            .record_media_snapshot(
                file_version_id,
                None,
                serde_json::json!({
                    "container": "mkv",
                    "video_codec": "h264",
                    "streams": [
                        {
                            "id": "stream-0",
                            "index": 0,
                            "kind": "video",
                            "codec_name": "h264",
                            "disposition": {"default": true}
                        },
                        {
                            "id": "stream-audio-1",
                            "index": 1,
                            "kind": "audio",
                            "codec_name": "aac",
                            "language": "eng",
                            "channels": 2,
                            "disposition": {"default": false, "forced": false}
                        }
                    ]
                }),
                T0,
            )
            .await
            .unwrap();
    }

    async fn point_default_staging_at_self(&self) {
        sqlx::query("UPDATE library_roots SET default_staging_root_id = id WHERE id = ?")
            .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
            .execute(self.cp.pool_for_test())
            .await
            .unwrap();
    }

    /// Seed a second active root in the test library and make it the test
    /// root's `column` default — the two-root shape whose write the declaration
    /// must name (#484).
    async fn point_default_at_second_root(&self, column: &str) -> StorageRootId {
        sqlx::query(
            "INSERT INTO library_roots \
             (id, library_id, owner_node_id, provider_kind, provider_locator, display_locator, \
              state, root_epoch, activation_identity, include_globs, exclude_globs, \
              extension_allowlist, scan_mode, symlink_policy, hidden_file_policy, max_depth, \
              stability_seconds, debounce_seconds, default_output_root_id, \
              default_staging_root_id, default_backup_root_id, enabled, created_at, updated_at) \
             SELECT 9000002, library_id, owner_node_id, provider_kind, '/second', '/second', \
              state, root_epoch, 'second-root', include_globs, exclude_globs, \
              extension_allowlist, scan_mode, symlink_policy, hidden_file_policy, max_depth, \
              stability_seconds, debounce_seconds, NULL, NULL, NULL, enabled, created_at, \
              updated_at FROM library_roots WHERE id = ?",
        )
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(self.cp.pool_for_test())
        .await
        .unwrap();
        sqlx::query(&format!(
            "UPDATE library_roots SET {column} = 9000002 WHERE id = ?"
        ))
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(self.cp.pool_for_test())
        .await
        .unwrap();
        StorageRootId(9_000_002)
    }

    async fn point_default_backup_at_self(&self) {
        sqlx::query("UPDATE library_roots SET default_backup_root_id = id WHERE id = ?")
            .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
            .execute(self.cp.pool_for_test())
            .await
            .unwrap();
    }

    async fn find_ticket(&self, node_id: &str, branch_id: &str) -> Option<Ticket> {
        find_ticket(&self.cp, self.job_id, node_id, branch_id).await
    }

    async fn ticket(&self, node_id: &str, branch_id: &str) -> WorkflowTicketPayload {
        let ticket = find_ticket(&self.cp, self.job_id, node_id, branch_id)
            .await
            .unwrap_or_else(|| panic!("missing ticket {node_id}/{branch_id}"));
        parse_workflow_payload(&ticket)
    }

    async fn assert_no_ticket(&self, node_id: &str, branch_id: &str) {
        assert!(
            find_ticket(&self.cp, self.job_id, node_id, branch_id)
                .await
                .is_none(),
            "unexpected ticket {node_id}/{branch_id}"
        );
    }

    async fn assert_ticket_count(&self, expected: i64) {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tickets WHERE job_id = ?")
            .bind(i64::try_from(self.job_id.0).unwrap())
            .fetch_one(self.cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(count, expected);
    }

    async fn assert_dependency_count(&self, expected: i64) {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ticket_dependencies td \
             JOIN tickets t ON t.id = td.ticket_id \
             WHERE t.job_id = ?",
        )
        .bind(i64::try_from(self.job_id.0).unwrap())
        .fetch_one(self.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(count, expected);
    }

    /// Seed a succeeded scan ticket whose result entries name real rooted rows
    /// (see [`scanner_entry`]): probe children render dispatch envelopes from
    /// them, so fabricated location ids can no longer pass expansion.
    async fn seed_scan_ticket(&self, entries: Vec<Value>) -> Ticket {
        self.seed_succeeded_ticket_in_branch(
            "scan",
            scan_branch_context(),
            OperationKind::ScanLibrary,
            serde_json::json!({}),
            serde_json::json!({ "files": entries }),
        )
        .await
    }
}

async fn set_ticket_succeeded(
    cp: &ControlPlane,
    ticket_id: TicketId,
    result: Value,
    now: OffsetDateTime,
) {
    sqlx::query(
        "UPDATE tickets SET state = 'succeeded', result = ?, state_changed_at = ?, \
         epoch = epoch + 1 WHERE id = ?",
    )
    .bind(serde_json::to_string(&result).unwrap())
    .bind(format_time(now))
    .bind(i64::try_from(ticket_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

async fn find_ticket(
    cp: &ControlPlane,
    job_id: JobId,
    node_id: &str,
    branch_id: &str,
) -> Option<Ticket> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT id FROM tickets \
         WHERE job_id = ? \
           AND json_extract(payload, '$.node_id') = ? \
           AND json_extract(payload, '$.branch_id') = ? \
         LIMIT 1",
    )
    .bind(i64::try_from(job_id.0).unwrap())
    .bind(node_id)
    .bind(branch_id)
    .fetch_optional(cp.pool_for_test())
    .await
    .unwrap();
    let (id,) = row?;
    cp.tickets()
        .get(TicketId(u64::try_from(id).unwrap()))
        .await
        .unwrap()
}

fn parse_workflow_payload(ticket: &Ticket) -> WorkflowTicketPayload {
    WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload.clone()).unwrap()
}

fn node_ids(tickets: &[Ticket]) -> Vec<String> {
    tickets
        .iter()
        .map(parse_workflow_payload)
        .map(|payload| payload.node_id)
        .collect()
}

fn branch_for_seed(branch_id: &str, operation: OperationKind) -> BranchContext {
    if operation == OperationKind::IdentifyMedia {
        branch_context_with_probe_codec(branch_id, "h264")
    } else {
        BranchContext {
            branch_id: branch_id.to_owned(),
            path: format!("/library/{branch_id}.mkv"),
            probe_codec: Some("h264".to_owned()),
            source_file: Some(source_file_for_branch(branch_id)),
            storage_source: Some(seed_storage_source(operation)),
        }
    }
}

/// A transform branch on the real test root, whose configured defaults its
/// children resolve their destinations from.
fn transform_branch(branch_id: &str) -> BranchContext {
    BranchContext {
        storage_source: Some(TicketStorageSource::Location {
            storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
            file_location_id: SEED_LOCATION,
        }),
        ..branch_for_seed(branch_id, OperationKind::TranscodeVideo)
    }
}

/// A scan addresses its root; every other seeded branch addresses a location.
fn seed_storage_source(operation: OperationKind) -> TicketStorageSource {
    if operation == OperationKind::ScanLibrary {
        TicketStorageSource::Root {
            storage_root_id: SEED_ROOT,
        }
    } else {
        TicketStorageSource::Location {
            storage_root_id: SEED_ROOT,
            file_location_id: SEED_LOCATION,
        }
    }
}

fn ticket_kind(operation: OperationKind) -> TicketOperation {
    TicketOperation::new(format!(
        "synthetic.workflow.operation.{}",
        serde_json::to_value(operation).unwrap().as_str().unwrap()
    ))
    .unwrap()
}

fn timing() -> EffectiveTiming {
    EffectiveTiming::for_test(25, 10)
}

fn source_file_for_branch(branch_id: &str) -> Value {
    source_file_for_branch_with_size(branch_id, 4_200_000_000_u64)
}

fn source_file_for_branch_with_size(branch_id: &str, size_bytes: u64) -> Value {
    serde_json::json!({
        "path": format!("/library/{branch_id}.mkv"),
        "size_bytes": size_bytes,
        "content_hash": format!("blake3:{branch_id}"),
        "local_file_key": format!("/library/{branch_id}.mkv"),
        "file_location_id": SEED_LOCATION.0
    })
}

/// A scan addresses its root; the shared fixture root is where
/// [`WorkflowExpansionFixture::seed_rooted_source_at`] plants real rows.
fn scan_branch_context() -> BranchContext {
    BranchContext {
        branch_id: "root".to_owned(),
        path: "/library".to_owned(),
        probe_codec: None,
        source_file: None,
        storage_source: Some(TicketStorageSource::Root {
            storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
        }),
    }
}

/// A branch whose bytes are the rooted row `location_id` names: what a probe,
/// remux, or transcode child's envelope needs to resolve its source.
fn rooted_branch_context(
    branch_id: &str,
    location_id: FileLocationId,
    probe_codec: Option<&str>,
) -> BranchContext {
    BranchContext {
        branch_id: branch_id.to_owned(),
        path: format!("/library/{branch_id}.mkv"),
        probe_codec: probe_codec.map(ToOwned::to_owned),
        source_file: Some(source_file_for_branch(branch_id)),
        storage_source: Some(TicketStorageSource::Location {
            storage_root_id: voom_store::test_support::TEST_STORAGE_ROOT_ID,
            file_location_id: location_id,
        }),
    }
}

/// One scan-result entry naming a real discovered location: the facts block is
/// what probe children pin into their dispatch envelopes.
fn scanner_entry(
    path: &str,
    size_bytes: u64,
    content_hash: &str,
    location_id: FileLocationId,
) -> Value {
    serde_json::json!({
        "path": path,
        "size_bytes": size_bytes,
        "content_hash": content_hash,
        "local_file_key": path,
        "file_location_id": location_id.0,
    })
}

/// The rendered `media_dispatch` an agent-run transform leaves on its ticket:
/// enough for the backup child's render to read the recorded staged output.
fn transform_parent_envelope(output_locator: &str) -> Value {
    transform_parent_envelope_on(
        voom_store::test_support::TEST_STORAGE_ROOT_ID,
        output_locator,
    )
}

/// [`transform_parent_envelope`] whose planned output lands in `output_root`.
fn transform_parent_envelope_on(output_root: StorageRootId, output_locator: &str) -> Value {
    serde_json::json!({
        "media_dispatch": {
            "operation": "transcode_video",
            "output": {
                "storage_root_id": output_root.0,
                "provider_relative_locator": output_locator,
                "overwrite": false,
            },
        }
    })
}

fn format_time(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Iso8601::DEFAULT)
        .unwrap()
}

// --- source-threading readers ---
//
// Present-but-unreadable must not read as absent: absent legitimately means the
// parent addresses its root, so a malformed value would widen the child from one
// location to read+write on the whole root, and the child's own payload and
// declaration would then agree.

fn payload(rendered: Value) -> WorkflowTicketPayload {
    // This step is the hop that matters: it is not byte-touching, so the
    // payload gate never inspects its rendered_payload, yet its two source fields
    // decide what its byte-touching children may declare.
    WorkflowTicketPayload::new_for_test(
        "wf",
        "plan",
        "quality",
        "file-000",
        OperationKind::IdentifyMedia,
        rendered,
    )
}

/// Values that are present but not a usable id. Each must be an error.
fn malformed_ids() -> Vec<(&'static str, Value)> {
    vec![
        // The realistic one: any JSON tool that stringifies integers past 2^53.
        ("string", serde_json::json!("9000001")),
        ("float", serde_json::json!(9_000_001.5)),
        ("negative", serde_json::json!(-1)),
        ("zero", serde_json::json!(0)),
        ("null", serde_json::Value::Null),
        ("bool", serde_json::json!(true)),
        ("object", serde_json::json!({"id": 1})),
    ]
}

#[test]
fn a_malformed_source_location_id_is_rejected_rather_than_read_as_absent() {
    for (label, value) in malformed_ids() {
        let payload = payload(serde_json::json!({
            "source_storage_root_id": 3,
            "source_location_id": value,
        }));

        let error = parent_storage_source(&payload).unwrap_err();

        assert!(
            matches!(error, voom_core::VoomError::Config(_)),
            "{label} produced {error:?}"
        );
        assert!(
            error.to_string().contains("source_location_id"),
            "{label} message was {error}"
        );
    }
}

#[test]
fn an_absent_source_location_id_still_means_the_parent_addresses_its_root() {
    let payload = payload(serde_json::json!({ "source_storage_root_id": 3 }));

    assert_eq!(
        parent_storage_source(&payload).unwrap(),
        TicketStorageSource::Root {
            storage_root_id: StorageRootId(3),
        }
    );
}

#[test]
fn a_well_formed_pair_addresses_the_location() {
    let payload = payload(serde_json::json!({
        "source_storage_root_id": 3,
        "source_location_id": 7,
    }));

    assert_eq!(
        parent_storage_source(&payload).unwrap(),
        TicketStorageSource::Location {
            storage_root_id: StorageRootId(3),
            file_location_id: FileLocationId(7),
        }
    );
}

#[test]
fn a_malformed_or_absent_source_storage_root_id_is_rejected() {
    for (label, value) in malformed_ids() {
        let payload = payload(serde_json::json!({ "source_storage_root_id": value }));

        let error = parent_storage_root(&payload).unwrap_err();

        assert!(
            matches!(error, voom_core::VoomError::Config(_)),
            "{label} produced {error:?}"
        );
    }

    let absent = payload(serde_json::json!({}));
    let error = parent_storage_root(&absent).unwrap_err();
    assert!(
        error.to_string().contains("source_storage_root_id"),
        "message was {error}"
    );
}

#[test]
fn a_malformed_location_never_widens_a_child_to_the_whole_root() {
    // The regression this file exists for, stated as the observable outcome: the
    // widened shape must be unreachable from a malformed input.
    let widened = TicketStorageSource::Root {
        storage_root_id: StorageRootId(3),
    };
    for (label, value) in malformed_ids() {
        let payload = payload(serde_json::json!({
            "source_storage_root_id": 3,
            "source_location_id": value,
        }));

        assert!(
            parent_storage_source(&payload).is_err_and(|_| true),
            "{label} must not resolve at all"
        );
        assert_ne!(
            parent_storage_source(&payload).ok(),
            Some(widened),
            "{label} widened the child to the whole root"
        );
    }
}

/// Declare a seeded ticket the way a renderer would: an output-producing parent
/// writes where its envelope says, else into its own source root.
fn seed_declaration(
    operation: OperationKind,
    branch: &BranchContext,
    rendered_payload: &mut Value,
) -> Option<voom_core::ArtifactAccessDeclaration> {
    let destination = destination_role(operation).and_then(|_| {
        envelope::parent_envelope_output(rendered_payload)
            .map(|(root, _)| root)
            .or_else(|| {
                branch
                    .storage_source
                    .map(TicketStorageSource::storage_root_id)
            })
    });
    declare(
        operation,
        branch.storage_source.as_ref(),
        destination,
        rendered_payload,
    )
    .unwrap()
}

#[test]
fn a_parent_destination_root_is_required_and_must_match_its_envelope() {
    let ok = payload(serde_json::json!({
        "destination_storage_root_id": 5,
        "media_dispatch": {"output": {
            "storage_root_id": 5,
            "provider_relative_locator": "staged/a.mkv",
        }},
    }));
    assert_eq!(parent_destination_root(&ok).unwrap(), StorageRootId(5));

    let absent = payload(serde_json::json!({ "source_storage_root_id": 3 }));
    let error = parent_destination_root(&absent).unwrap_err();
    assert!(error.to_string().contains("destination_storage_root_id"));

    let zero = payload(serde_json::json!({ "destination_storage_root_id": 0 }));
    assert!(parent_destination_root(&zero).is_err());

    let disagree = payload(serde_json::json!({
        "destination_storage_root_id": 5,
        "media_dispatch": {"output": {
            "storage_root_id": 6,
            "provider_relative_locator": "staged/a.mkv",
        }},
    }));
    let error = parent_destination_root(&disagree).unwrap_err();
    assert!(error.to_string().contains("does not match"), "{error}");
}
