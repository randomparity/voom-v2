use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use time::OffsetDateTime;
use voom_core::{
    ArtifactAccessMode, FileVersionId, NodeId, OperationKind, TicketOperation, VoomError, WorkerId,
    WorkerReadiness,
};
use voom_policy::{
    CompiledPolicy, DiagnosticSeverity, DiagnosticStage, PolicyDiagnostic, PolicyTool,
    SourceLocation, SourceSpan, compile_policy,
};
use voom_store::repo::execution::nodes::NodeKind;
use voom_store::repo::execution::workers::{NewCapability, NewGrant, NewWorker, WorkerKind};
use voom_store::repo::library::libraries::{LibraryMediaKind, NewLibrary};
use voom_store::repo::library::library_roots::{
    HiddenFilePolicy, LibraryScanMode, NewLibraryRoot, SymlinkPolicy,
};
use voom_store::repo::media::identity::{DiscoveredFile, IngestOutcome};
use voom_worker_protocol::{
    NvidiaVideoAcceleratorDescriptor, VaapiVideoAcceleratorDescriptor, VideoAcceleratorDescriptor,
    VideoToolboxDecodeCapability, VideoToolboxVideoAcceleratorDescriptor,
};

use super::{PolicyToolTarget, UnavailableTool, format_unavailable_tools, guidance};
use crate::cases::cp;
use crate::cases::execution::remote_execution::{
    RemoteActivateInput, RemoteWorkerDeclaration, RemoteWorkerReadinessInput,
};
use crate::cases::policy::policy_inputs::PolicyInputFromScanInput;
use crate::cases::workers::nodes::RegisterNodeInput;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn next_seq() -> usize {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[test]
fn unavailable_tools_are_reported_in_observation_order_with_guidance() {
    let message = format_unavailable_tools(
        "published",
        &[
            UnavailableTool {
                subject: "mkvtoolnix".to_owned(),
                reason: "denied".to_owned(),
                guidance: guidance(PolicyTool::Mkvtoolnix),
            },
            UnavailableTool {
                subject: "ffmpeg".to_owned(),
                reason: "stale".to_owned(),
                guidance: guidance(PolicyTool::Ffmpeg),
            },
        ],
    );

    assert_eq!(
        message,
        "tool requirement preflight failed for policy `published`:\n\
         - mkvtoolnix: denied; run a node agent with an mkvtoolnix worker on this storage \
         owner (voom agent documentation)\n\
         - ffmpeg: stale; run a node agent with an ffmpeg worker on this storage owner \
         (voom agent documentation)"
    );
}

#[test]
fn videotoolbox_profiles_do_not_require_a_software_worker() {
    let policy = compile_policy(
        "policy \"videotoolbox\" { \
         phase encode { transcode video to hevc { \
         encoder: hevc_videotoolbox bitrate_kbps: 8000 preset: default \
         codec_profile: main pixel_format: yuv420p decode: video_toolbox } } }",
    )
    .unwrap()
    .policy;

    let requirements = super::policy_video_backend_requirements(&policy).unwrap();

    assert!(!requirements.software);
    assert!(requirements.nvidia.is_empty());
    assert!(requirements.videotoolbox.hardware_decode);
    assert!(
        requirements
            .videotoolbox_encoders
            .contains("hevc_videotoolbox")
    );
}

/// Acceptance criterion 1: a healthy remote owner satisfies all three tokens
/// through the same durable readiness facts every other path uses.
#[tokio::test]
async fn a_healthy_remote_owner_satisfies_ffmpeg_ffprobe_and_mkvtoolnix() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "healthy-media-node",
        &[
            ("ffmpeg", &[OperationKind::TranscodeVideo]),
            ("mkvtoolnix", &[OperationKind::Remux]),
            ("ffprobe", &[OperationKind::ProbeFile]),
        ],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;

    cp.preflight_policy_tools(
        &mut policy_requiring(&["ffmpeg", "ffprobe", "mkvtoolnix"]),
        &one_target(file_version_id),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_declared_remote_worker_is_not_ready_until_child_startup_is_persisted() {
    let (cp, _tmp) = cp().await;
    let registered = cp
        .register_node(RegisterNodeInput {
            name: "starting-media-node".to_owned(),
            kind: NodeKind::Remote,
            heartbeat_ttl_seconds: 60,
            metadata: json!({}),
        })
        .await
        .unwrap();
    let incarnation_id = "00000000000000000000000000000424".parse().unwrap();
    let activation = cp
        .remote_activate(RemoteActivateInput {
            storage_roots: Vec::new(),
            max_parallel_jobs: 1,
            node_id: registered.node.id,
            token: registered.token.clone(),
            idempotency_key: "activate-starting-media-node".to_owned(),
            request_hash: "activate-starting-media-node-body".to_owned(),
            incarnation_id,
            workers: vec![RemoteWorkerDeclaration {
                logical_name: "ffmpeg".to_owned(),
                operations: vec![OperationKind::TranscodeVideo],
                artifact_access: vec![ArtifactAccessMode::SharedMount],
                accelerator: None,
                max_parallel: 1,
            }],
        })
        .await
        .unwrap();
    let file_version_id = owned_root_with_file(&cp, registered.node.id).await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("declared but not ready"),
        "{error}"
    );

    cp.remote_worker_readiness(RemoteWorkerReadinessInput {
        node_id: registered.node.id,
        token: registered.token,
        incarnation_id,
        worker_id: activation.workers[0].worker_id,
        readiness: WorkerReadiness::Ready,
        quality_metrics: Vec::new(),
        scorers: Vec::new(),
    })
    .await
    .unwrap();
    cp.preflight_policy_tools(
        &mut policy_requiring(&["ffmpeg"]),
        &one_target(file_version_id),
    )
    .await
    .unwrap();
}

/// Acceptance criterion 2: ownership decides. A fully healthy node contributes
/// nothing to a target whose storage lives on another node.
#[tokio::test]
async fn a_healthy_worker_on_a_different_node_does_not_satisfy_the_target() {
    let (cp, _tmp) = cp().await;
    let _healthy = activate_owner_node(
        &cp,
        "healthy-other-node",
        &[
            ("ffmpeg", &[OperationKind::TranscodeVideo]),
            ("ffprobe", &[OperationKind::ProbeFile]),
            ("mkvtoolnix", &[OperationKind::Remux]),
        ],
    )
    .await;
    let starved = activate_owner_node(
        &cp,
        "starved-target-node",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, starved.node_id).await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("on node \"starved-target-node\""),
        "{message}"
    );
    assert!(
        !message.contains("healthy-other-node"),
        "the healthy node leaked into the diagnostic: {message}"
    );
}

/// Hardware readiness is part of the same owner-scoped ffmpeg observation:
/// a suitable accelerator on another active node cannot satisfy this target.
#[tokio::test]
async fn video_hardware_on_a_different_node_does_not_satisfy_the_target() {
    let (cp, _tmp) = cp().await;
    let other = activate_owner_node(
        &cp,
        "vaapi-other-node",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    cp.record_capability(NewCapability {
        worker_id: other.workers[0].worker_id,
        operation: TicketOperation::from(OperationKind::TranscodeVideo),
        codecs: Vec::new(),
        hardware: vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        artifact_access: vec![ArtifactAccessMode::SharedMount.as_str().to_owned()],
        extra: vaapi_accelerator_extra(&["hevc_vaapi"], &["hevc"]),
    })
    .await
    .unwrap();
    let target = activate_owner_node(
        &cp,
        "software-target-node",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, target.node_id).await;

    let error = cp
        .preflight_policy_tools(&mut vaapi_policy(""), &one_target(file_version_id))
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("software-target-node"), "{message}");
    assert!(!message.contains("voom worker run-local"), "{message}");
    assert!(
        message.contains("probe-verified VAAPI accelerator descriptor"),
        "{message}"
    );
}

#[tokio::test]
async fn activation_descriptors_satisfy_owner_preflight_for_every_video_backend() {
    let (cp, _tmp) = cp().await;
    let nvidia_token = "nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let descriptors_and_policies = vec![
        (
            "nvidia-owner",
            VideoAcceleratorDescriptor::Nvidia(NvidiaVideoAcceleratorDescriptor {
                hardware_token: nvidia_token.to_owned(),
                device_uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
                device_name: "RTX A6000".to_owned(),
                driver_version: "595.80".to_owned(),
                encoders: vec!["hevc_nvenc".to_owned()],
                decoders: vec!["hevc_cuvid".to_owned()],
                max_sessions: 2,
                encode_pixel_formats: vec!["yuv420p".to_owned()],
            }),
            compile_policy(
                "policy \"remote-nvidia\" { \
                 metadata { requires_tools: [ffmpeg] } \
                 phase encode { transcode video to hevc { \
                 encoder: hevc_nvenc cq: 23 preset: p4 decode: nvidia } } }",
            )
            .unwrap()
            .policy,
        ),
        (
            "vaapi-owner",
            VideoAcceleratorDescriptor::Vaapi(VaapiVideoAcceleratorDescriptor {
                pci_address: "0000:f4:00.0".to_owned(),
                device_name: "Radeon Pro".to_owned(),
                driver_version: "Mesa 26.1".to_owned(),
                encoders: vec!["hevc_vaapi".to_owned()],
                decoders: vec!["hevc".to_owned()],
                max_sessions: 2,
                encode_pixel_formats: vec!["nv12".to_owned()],
            }),
            vaapi_policy(" decode: vaapi"),
        ),
        (
            "videotoolbox-owner",
            VideoAcceleratorDescriptor::VideoToolbox(VideoToolboxVideoAcceleratorDescriptor {
                hardware_token: "videotoolbox:abc123".to_owned(),
                resource_id: "abc123".to_owned(),
                model_identifier: "Mac17,6".to_owned(),
                chip_name: "Apple M5 Max".to_owned(),
                macos_version: "26.0".to_owned(),
                macos_build: "25A123".to_owned(),
                encoders: vec!["hevc_videotoolbox".to_owned()],
                decoders: vec![VideoToolboxDecodeCapability {
                    codec: "hevc".to_owned(),
                    pixel_formats: vec!["yuv420p".to_owned()],
                }],
                max_sessions: 2,
            }),
            compile_policy(
                "policy \"remote-videotoolbox\" { \
                 metadata { requires_tools: [ffmpeg] } \
                 phase encode { transcode video to hevc { \
                 encoder: hevc_videotoolbox bitrate_kbps: 8000 preset: default \
                 codec_profile: main pixel_format: yuv420p decode: video_toolbox } } }",
            )
            .unwrap()
            .policy,
        ),
    ];

    for (slug, descriptor, mut policy) in descriptors_and_policies {
        let file_version_id = activate_accelerated_owner_with_file(&cp, slug, descriptor).await;
        cp.preflight_policy_tools(&mut policy, &one_target(file_version_id))
            .await
            .unwrap();
    }
}

fn goal_policy(settings: &str) -> CompiledPolicy {
    compile_policy(&format!(
        "policy \"goal\" {{ phase encode {{ \
         transcode video to hevc {{ goal: balanced {settings} }} }} }}"
    ))
    .unwrap()
    .policy
}

fn nvenc_descriptor(encode_pixel_formats: &[&str]) -> VideoAcceleratorDescriptor {
    VideoAcceleratorDescriptor::Nvidia(NvidiaVideoAcceleratorDescriptor {
        hardware_token: "nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        device_uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        device_name: "RTX A6000".to_owned(),
        driver_version: "595.80".to_owned(),
        encoders: vec!["hevc_nvenc".to_owned()],
        decoders: Vec::new(),
        max_sessions: 2,
        encode_pixel_formats: encode_pixel_formats
            .iter()
            .map(|format| (*format).to_owned())
            .collect(),
    })
}

/// Either worker can serve some files, so a node with one of them may start.
#[tokio::test]
async fn a_goal_needs_a_software_or_an_nvidia_worker() {
    let (cp, _tmp) = cp().await;
    let on_gpu =
        activate_accelerated_owner_with_file(&cp, "gpu", nvenc_descriptor(&["yuv420p"])).await;
    let transcode: &[OperationKind] = &[OperationKind::TranscodeVideo];
    let software = activate_owner_node(&cp, "cpu", &[("ffmpeg", transcode)]).await;
    let on_cpu = owned_root_with_file(&cp, software.node_id).await;
    for file in [on_gpu, on_cpu] {
        cp.preflight_policy_tools(&mut goal_policy(""), &one_target(file))
            .await
            .unwrap();
    }

    let vaapi = VideoAcceleratorDescriptor::Vaapi(VaapiVideoAcceleratorDescriptor {
        pci_address: "0000:f4:00.0".to_owned(),
        device_name: "Radeon Pro".to_owned(),
        driver_version: "Mesa 26.1".to_owned(),
        encoders: vec!["hevc_vaapi".to_owned()],
        decoders: Vec::new(),
        max_sessions: 2,
        encode_pixel_formats: vec!["nv12".to_owned()],
    });
    let on_vaapi = activate_accelerated_owner_with_file(&cp, "vaapi", vaapi).await;
    let error = cp
        .preflight_policy_tools(&mut goal_policy(""), &one_target(on_vaapi))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("a goal requires"), "{error}");
}

#[tokio::test]
async fn each_file_gets_the_jobs_that_its_own_node_has_proven() {
    let (cp, _tmp) = cp().await;
    let on_gpu = activate_accelerated_owner_with_file(
        &cp,
        "gpu",
        nvenc_descriptor(&["yuv420p", "yuv420p10le"]),
    )
    .await;
    let on_old_gpu =
        activate_accelerated_owner_with_file(&cp, "old-gpu", nvenc_descriptor(&["yuv420p"])).await;
    let transcode: &[OperationKind] = &[OperationKind::TranscodeVideo];
    let software = activate_owner_node(&cp, "cpu", &[("ffmpeg", transcode)]).await;
    let on_cpu = owned_root_with_file(&cp, software.node_id).await;
    sqlx::query(
        "UPDATE worker_capabilities SET extra = json_set(extra, '$.quality_metrics', \
         json('[\"vmaf\"]'))",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    let versions = [on_cpu, on_gpu, on_old_gpu];
    let job = |file_version_id, ten_bit| voom_plan::ProvenNvenc {
        file_version_id,
        metric: voom_core::QualityMetric::Vmaf,
        ten_bit,
    };

    let proven = cp
        .proven_nvenc_for_planning(&goal_policy(""), &versions)
        .await
        .unwrap();
    assert_eq!(
        proven,
        [
            job(on_gpu, false),
            job(on_gpu, true),
            job(on_old_gpu, false)
        ]
    );
    let stated = cp
        .proven_nvenc_for_planning(&goal_policy("encoder: hevc_nvenc"), &versions)
        .await
        .unwrap();
    assert!(stated.is_empty(), "the policy names its encoder");
}

/// The plan that a user sees before a run names the encoder that the run will use.
#[tokio::test]
async fn every_plan_before_a_run_names_the_encoder_of_the_run() {
    let (cp, _tmp) = cp().await;
    let file_version_id =
        activate_accelerated_owner_with_file(&cp, "gpu", nvenc_descriptor(&["yuv420p"])).await;
    let payload = json!({
        "container": {"format_name": "matroska,webm"},
        "streams": [{
            "id": "video-0", "index": 0, "kind": "video", "codec_name": "h264", "width": 1920,
            "height": 1080, "pixel_format": "yuv420p", "interlaced": false
        }]
    });
    let snapshot = cp
        .record_media_snapshot(file_version_id, None, payload, T0)
        .await
        .unwrap();
    let source = "policy \"goal\" { phase video { transcode video to hevc { goal: balanced } } }";
    let policy = cp.create_policy_document("goal", source).await.unwrap();
    let input = cp
        .create_policy_input_set_from_scan(PolicyInputFromScanInput {
            slug: "goal".to_owned(),
            file_version_id,
            media_snapshot_id: snapshot.id,
            container: "mkv".to_owned(),
            video_codec: "h264".to_owned(),
        })
        .await
        .unwrap();
    let (version, input) = (policy.version.id, input.input_set_id);

    sqlx::query(
        "UPDATE worker_capabilities SET extra = json_set(extra, '$.quality_metrics', json(?))",
    )
    .bind("[\"vmaf\"]")
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    let plan = cp
        .plan_accepted_policy_version_with_input_set(version, input)
        .await
        .unwrap();
    let report = cp.generate_compliance_report(version, input).await.unwrap();
    let (first, _) = cp
        .prepare_phase_barrier_run_inputs(version, input, false)
        .await
        .unwrap();
    for (name, plan) in [("plan", plan), ("report", report.plan), ("run", first)] {
        let profile = &plan.nodes[0].operation_payload["resolved_profile"];
        assert_eq!(profile["encoder"], "hevc_nvenc", "{name}");
    }
}

/// The retired run-local providers keep perfect eligibility rows, yet they own
/// no storage and cannot serve any target after ADR 0075.
#[tokio::test]
async fn supervisor_owned_run_local_providers_do_not_satisfy_owned_targets() {
    let (cp, _tmp) = cp().await;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let local = cp
        .register_supervisor_worker(NewWorker {
            name: "local-ffmpeg-still-running".to_owned(),
            kind: WorkerKind::Local,
            registered_at: cp.clock().now(),
            node_id: None,
        })
        .await
        .unwrap();
    cp.record_capability(NewCapability {
        worker_id: local.id,
        operation: operation.clone(),
        codecs: Vec::new(),
        hardware: Vec::new(),
        artifact_access: Vec::new(),
        extra: json!({}),
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: local.id,
        can_execute: vec![operation],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: json!({}),
    })
    .await
    .unwrap();
    let scanner_only = activate_owner_node(
        &cp,
        "owner-without-providers",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    remove_node_workers(&cp, scanner_only.node_id).await;
    let file_version_id = owned_root_with_file(&cp, scanner_only.node_id).await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("no agent-supervised workers are registered"),
        "{message}"
    );
}

/// An owner node that can vouch for no worker says so, ahead of the backend
/// line, for a policy that names no tool token.
///
/// Tool observation reports a node's readiness problem once per required tool
/// token. A policy whose only owner-scoped requirement is the video backend
/// observes an empty tool list, so that reason had nowhere to go and the
/// operator was left with "run a node agent with an unbound ffmpeg worker" —
/// unactionable when the agent is already running but has no workers bound to
/// its active incarnation. Order is asserted because the cause is what the
/// operator needs first; the backend line only says which worker to bind.
#[tokio::test]
async fn an_unready_owner_reports_its_own_reason_before_the_missing_backend() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "owner-without-media-workers",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    remove_node_workers(&cp, owner.node_id).await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;

    let error = cp
        .preflight_policy_tools(
            &mut software_transcode_policy(),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    let reason = message
        .find(
            "owner node \"owner-without-media-workers\" can vouch for no worker: no \
             agent-supervised workers are registered",
        )
        .unwrap_or_else(|| panic!("the node's own reason is missing: {message}"));
    let backend = message
        .find("software transcode profiles require an unbound ffmpeg worker")
        .unwrap_or_else(|| panic!("the missing backend is no longer named: {message}"));
    assert!(reason < backend, "the reason must lead: {message}");
}

/// Acceptance criterion 3, stale/retired leg: dead rows bound to the active
/// incarnation are named as such instead of silently failing dispatch later.
#[tokio::test]
async fn stale_and_retired_workers_report_a_per_node_reason() {
    let (cp, _tmp) = cp().await;
    let activated = activate_owner_node(
        &cp,
        "decaying-node",
        &[
            ("ffmpeg", &[OperationKind::TranscodeVideo]),
            ("mkvtoolnix", &[OperationKind::Remux]),
        ],
    )
    .await;
    for worker in &activated.workers {
        set_worker_status(&cp, worker.worker_id, "retired").await;
    }
    let file_version_id = owned_root_with_file(&cp, activated.node_id).await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg", "mkvtoolnix"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains(
            "every worker bound to the active incarnation is declared but not ready, stale, or retired"
        ),
        "{message}"
    );
    assert_eq!(message.matches("- ffmpeg on node").count(), 1);
    assert_eq!(message.matches("- mkvtoolnix on node").count(), 1);
}

/// Acceptance criterion 3, failed-child leg: a node that registered but whose
/// agent never completed activation carries no active incarnation, and
/// preflight reports exactly that residue instead of guessing a host.
#[tokio::test]
async fn a_node_without_an_active_incarnation_reports_it() {
    let (cp, _tmp) = cp().await;
    let owner_id = sqlx::query(
        "INSERT INTO nodes \
         (name, kind, status, registered_at, last_seen_at, heartbeat_ttl_seconds, \
          auth_token_hash, auth_token_hint, metadata) \
         VALUES ('never-activated-node', 'remote', 'active', \
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', 60, 'hash', 'hint', '{}')",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap()
    .last_insert_rowid();
    let owner = NodeId(u64::try_from(owner_id).unwrap());
    let file_version_id = owned_root_with_file(&cp, owner).await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("owner node has no active agent incarnation"),
        "{message}"
    );
}

#[tokio::test]
async fn an_expired_owner_heartbeat_is_not_ready_before_the_stale_reaper_runs() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "expired-heartbeat-node",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;
    sqlx::query(
        "UPDATE nodes SET last_seen_at = '1970-01-01T00:00:00Z', \
         heartbeat_ttl_seconds = 1 WHERE id = ?1",
    )
    .bind(i64::try_from(owner.node_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    assert!(error.to_string().contains("heartbeat expired"), "{error}");
}

/// Wrong child identity, protocol-version mismatch, and executable-preflight
/// failure all end initial agent startup through this same durable residue.
#[tokio::test]
async fn a_child_startup_failure_reports_the_owner_node_stale() {
    let (cp, _tmp) = cp().await;
    let activated = activate_owner_node(
        &cp,
        "deactivated-node",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, activated.node_id).await;
    // The agent-side child tests exercise each startup boundary. Once the
    // agent reports that failure, the pointer clears, the node goes stale,
    // and the incarnation ends failed.
    sqlx::query(
        "UPDATE nodes SET status = 'stale', active_incarnation_id = NULL, \
         epoch = epoch + 1 WHERE id = ?1",
    )
    .bind(i64::try_from(activated.node_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE node_incarnations SET status = 'failed', ended_at = '1970-01-01T00:00:01Z', \
         end_reason = 'child_startup_failed' WHERE incarnation_id = ?1",
    )
    .bind(activated.incarnation_id.to_string())
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("remote node") && message.contains("is stale"),
        "{message}"
    );
}

/// Acceptance criterion 3, eligibility legs: deny wins over grant, a missing
/// grant row reads differently from a missing capability row, and each reason
/// lands on its own node's line.
#[tokio::test]
async fn denied_ungranted_and_uncapabled_workers_report_distinct_reasons() {
    let (cp, _tmp) = cp().await;
    let denied = activate_owner_node(
        &cp,
        "denied-node",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    cp.record_grant(NewGrant {
        worker_id: denied.workers[0].worker_id,
        can_execute: Vec::new(),
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: vec![TicketOperation::from(OperationKind::TranscodeVideo)],
        max_parallel: json!({}),
    })
    .await
    .unwrap();
    let ungranted = activate_owner_node(
        &cp,
        "ungranted-node",
        &[("ffprobe", &[OperationKind::ProbeFile])],
    )
    .await;
    delete_worker_grants(&cp, ungranted.workers[0].worker_id).await;
    let uncapabled = activate_owner_node(
        &cp,
        "uncapabled-node",
        &[("mkvtoolnix", &[OperationKind::Remux])],
    )
    .await;
    delete_worker_capabilities(&cp, uncapabled.workers[0].worker_id).await;
    let denied_file = owned_root_with_file(&cp, denied.node_id).await;
    let ungranted_file = owned_root_with_file(&cp, ungranted.node_id).await;
    let uncapabled_file = owned_root_with_file(&cp, uncapabled.node_id).await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg", "ffprobe", "mkvtoolnix"]),
            &[
                PolicyToolTarget {
                    ordinal: 0,
                    file_version_id: denied_file,
                },
                PolicyToolTarget {
                    ordinal: 1,
                    file_version_id: ungranted_file,
                },
                PolicyToolTarget {
                    ordinal: 2,
                    file_version_id: uncapabled_file,
                },
            ],
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("on node \"denied-node\"")
            && message.contains("denied and none is effective"),
        "{message}"
    );
    assert!(
        message.contains("on node \"ungranted-node\"")
            && message.contains("capability but no execute grant"),
        "{message}"
    );
    assert!(
        message.contains("on node \"uncapabled-node\"")
            && message.contains("do not advertise a matching capability"),
        "{message}"
    );
}

/// Acceptance criterion 4: multi-root policies report every unavailable
/// (node, tool) pair in one pass, ordered by node then metadata order.
#[tokio::test]
async fn multi_node_targets_report_all_unavailable_pairs_deterministically() {
    let (cp, _tmp) = cp().await;
    let first = activate_owner_node(
        &cp,
        "empty-node-one",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    let second = activate_owner_node(
        &cp,
        "empty-node-two",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    let first_file = owned_root_with_file(&cp, first.node_id).await;
    let second_file = owned_root_with_file(&cp, second.node_id).await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["mkvtoolnix", "ffmpeg"]),
            &[
                PolicyToolTarget {
                    ordinal: 0,
                    file_version_id: first_file,
                },
                PolicyToolTarget {
                    ordinal: 1,
                    file_version_id: second_file,
                },
            ],
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert_eq!(message.matches("on node \"empty-node-one\"").count(), 2);
    assert_eq!(message.matches("on node \"empty-node-two\"").count(), 2);
    let one_mkv = message
        .find("- mkvtoolnix on node \"empty-node-one\"")
        .unwrap();
    let one_ffmpeg = message.find("- ffmpeg on node \"empty-node-one\"").unwrap();
    let two_mkv = message
        .find("- mkvtoolnix on node \"empty-node-two\"")
        .unwrap();
    assert!(one_mkv < one_ffmpeg, "{message}");
    assert!(one_ffmpeg < two_mkv, "{message}");
}

/// A target with no live rooted location can never open bytes anywhere.
#[tokio::test]
async fn an_unlocated_target_is_reported_before_tool_observation() {
    let (cp, _tmp) = cp().await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(FileVersionId(424_242)),
        )
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("target 0"), "{message}");
    assert!(
        !message.contains("on node \""),
        "tools were observed despite no resolvable target: {message}"
    );
}

#[tokio::test]
async fn a_target_location_database_failure_propagates() {
    let (cp, _tmp) = cp().await;
    cp.pool_for_test().close().await;

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(FileVersionId(424_242)),
        )
        .await
        .unwrap_err();

    assert_eq!(error.code(), "DB_UNREACHABLE");
}

#[tokio::test]
async fn a_policy_without_owner_scoped_requirements_ignores_historical_location_shape() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "historical-location-owner",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let multi_location_version = owned_root_with_file(&cp, owner.node_id).await;
    let (root_id, observed_at): (i64, String) = sqlx::query_as(
        "SELECT storage_root_id, observed_at FROM file_locations \
         WHERE file_version_id = ?1 ORDER BY id ASC LIMIT 1",
    )
    .bind(i64::try_from(multi_location_version.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO file_locations \
         (file_version_id, address_state, storage_root_id, provider_relative_locator, observed_at) \
         VALUES (?1, 'rooted', ?2, 'historical-copy.mp4', ?3)",
    )
    .bind(i64::try_from(multi_location_version.0).unwrap())
    .bind(root_id)
    .bind(observed_at)
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    cp.preflight_policy_tools(
        &mut policy_requiring(&[]),
        &[
            PolicyToolTarget {
                ordinal: 0,
                file_version_id: FileVersionId(424_242),
            },
            PolicyToolTarget {
                ordinal: 1,
                file_version_id: multi_location_version,
            },
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_unavailable_storage_root_is_not_ready_even_with_a_healthy_owner() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "unavailable-root-owner",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;
    let root_id: i64 =
        sqlx::query_scalar("SELECT storage_root_id FROM file_locations WHERE file_version_id = ?1")
            .bind(i64::try_from(file_version_id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    sqlx::query("UPDATE library_roots SET state = 'unavailable' WHERE id = ?1")
        .bind(root_id)
        .execute(cp.pool_for_test())
        .await
        .unwrap();

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();

    assert!(
        error.to_string().contains("invalid state: unavailable"),
        "{error}"
    );
}

#[tokio::test]
async fn configured_roots_are_ready_under_the_scheduler_root_predicate() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "configured-root-owner",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;
    let root_id = root_id_for_file(&cp, file_version_id).await;
    sqlx::query(
        "UPDATE library_roots SET state = 'configured', activation_identity = NULL WHERE id = ?1",
    )
    .bind(root_id)
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    cp.preflight_policy_tools(
        &mut policy_requiring(&["ffmpeg"]),
        &one_target(file_version_id),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn retired_roots_are_unavailable_under_the_scheduler_root_predicate() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "retired-root-owner",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;
    let root_id = root_id_for_file(&cp, file_version_id).await;
    sqlx::query("UPDATE library_roots SET state = 'retired' WHERE id = ?1")
        .bind(root_id)
        .execute(cp.pool_for_test())
        .await
        .unwrap();

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("invalid state: retired"),
        "{error}"
    );
}

#[tokio::test]
async fn a_negative_root_epoch_is_database_corruption_not_unavailability() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "corrupt-root-owner",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;
    let root_id = root_id_for_file(&cp, file_version_id).await;
    voom_store::test_support::with_check_constraints_disabled(cp.pool_for_test(), |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE library_roots SET root_epoch = -1 WHERE id = ?1")
                .bind(root_id)
                .execute(connection)
                .await?;
            Ok(())
        })
    })
    .await
    .unwrap();

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "DB_UNREACHABLE");
    assert!(error.to_string().contains("invalid epoch: -1"), "{error}");
}
#[tokio::test]
async fn unavailable_requirements_are_aggregated_in_metadata_order() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "aggregating-node",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;
    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["mkvtoolnix", "ffmpeg"]),
            &one_target(file_version_id),
        )
        .await
        .unwrap_err()
        .to_string();

    let mkvtoolnix = error.find("- mkvtoolnix on node").unwrap();
    let ffmpeg = error.find("- ffmpeg on node").unwrap();
    assert!(mkvtoolnix < ffmpeg, "unexpected diagnostic order: {error}");
}

#[tokio::test]
async fn malformed_stored_requirements_fail_before_provider_observation() {
    let (cp, _tmp) = cp().await;
    let mut policy = policy_requiring(&[]);
    policy
        .metadata
        .insert("requires_tools".to_owned(), json!("ffmpeg"));

    let error = cp
        .preflight_policy_tools(&mut policy, &[])
        .await
        .unwrap_err();

    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(
        error
            .to_string()
            .contains("metadata.requires_tools must be an array")
    );
}

#[test]
fn typing_stored_requirements_removes_only_the_obsolete_warning() {
    let mut policy = policy_requiring(&["ffmpeg"]);
    let warning = |code: &str| PolicyDiagnostic {
        code: code.to_owned(),
        severity: DiagnosticSeverity::Warning,
        stage: DiagnosticStage::Validate,
        span: SourceSpan::new(0, 1),
        location: SourceLocation { line: 1, column: 1 },
        message: code.to_owned(),
        suggestion: None,
        related: Vec::new(),
    };
    policy
        .warnings
        .push(warning("metadata_requires_tools_deferred"));
    policy.warnings.push(warning("another_warning"));

    let tools = super::normalize_policy_tool_requirements(&mut policy).unwrap();

    assert_eq!(tools, vec![PolicyTool::Ffmpeg]);
    assert_eq!(policy.warnings.len(), 1);
    assert_eq!(policy.warnings[0].code, "another_warning");
}

#[tokio::test]
async fn gpu_bound_worker_does_not_satisfy_software_profile_preflight() {
    let (cp, _tmp) = cp().await;
    let worker = cp
        .register_supervisor_worker(NewWorker {
            name: "local-ffmpeg-gpu".to_owned(),
            kind: WorkerKind::Local,
            registered_at: cp.clock().now(),
            node_id: None,
        })
        .await
        .unwrap();
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let hardware_token = "nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    cp.record_capability(NewCapability {
        worker_id: worker.id,
        operation: operation.clone(),
        codecs: Vec::new(),
        hardware: vec![hardware_token.to_owned()],
        artifact_access: Vec::new(),
        extra: json!({
            "accelerator": {
                "backend": "nvidia",
                "hardware_token": hardware_token,
                "device_uuid": "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "device_name": "Test GPU",
                "driver_version": "595.80",
                "encoders": ["hevc_nvenc"],
                "decoders": ["h264_cuvid"],
                "max_sessions": 2
            }
        }),
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: worker.id,
        can_execute: vec![operation],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: json!({"transcode_video": 2}),
    })
    .await
    .unwrap();
    let policy = compile_policy(
        "policy \"software\" { \
         metadata { requires_tools: [ffmpeg] } \
         phase encode { transcode video to hevc { \
         encoder: libx265 crf: 23 preset: medium } } }",
    )
    .unwrap()
    .policy;

    let error = preflight_video_hardware_for_test(&cp, &policy, &[&worker])
        .await
        .unwrap_err();

    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(
        error
            .to_string()
            .contains("software transcode profiles require an unbound ffmpeg worker")
    );
}

/// The owner-node worker-visibility fact behind issue #549, at unit speed
/// rather than through the `workflow_dispatch`-only chaos-e2e suite.
///
/// A policy with no `requires_tools` metadata observes an empty tool list, so
/// `observe_node_tools` pushes no unavailability and the *only* signal that the
/// owner has no usable ffmpeg is the empty `live_worker_ids` reaching
/// `preflight_video_hardware`. A transcode-capable worker sitting on the owner
/// node but never bound to its active incarnation — what a bare
/// `register_worker` fixture produces — must therefore fail the software
/// backend, and the same worker bound through activation must satisfy it.
#[tokio::test]
async fn only_incarnation_bound_owner_workers_satisfy_software_preflight() {
    let (cp, _tmp) = cp().await;

    // Bound: activation binds the declared ffmpeg worker to the node's active
    // incarnation, so it reaches the hardware preflight as a software backend.
    let bound = activate_owner_node(
        &cp,
        "chaos-owner-bound",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let bound_file = owned_root_with_file(&cp, bound.node_id).await;

    cp.preflight_policy_tools(&mut software_transcode_policy(), &one_target(bound_file))
        .await
        .unwrap();

    // Unbound: same node, same capability and grant, but no incarnation
    // binding. `list_by_node` still returns it; preflight must still refuse.
    let unbound = activate_owner_node(
        &cp,
        "chaos-owner-unbound",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    remove_node_workers(&cp, unbound.node_id).await;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    // Exactly how the chaos-e2e fixture registered its worker: a plain
    // `register_worker`, then attached to the owner node without ever adopting
    // that node's active incarnation.
    let stray = cp
        .register_worker(crate::workers::RegisterWorkerInput {
            name: "chaos-librarian-ffmpeg".to_owned(),
            kind: voom_core::WorkerKind::Synthetic,
        })
        .await
        .unwrap();
    attach_worker_to_node(&cp, stray.id, unbound.node_id).await;
    cp.record_capability(NewCapability {
        worker_id: stray.id,
        operation: operation.clone(),
        codecs: Vec::new(),
        hardware: Vec::new(),
        artifact_access: Vec::new(),
        extra: json!({}),
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: stray.id,
        can_execute: vec![operation],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: json!({"transcode_video": 1}),
    })
    .await
    .unwrap();
    let unbound_file = owned_root_with_file(&cp, unbound.node_id).await;

    let error = cp
        .preflight_policy_tools(&mut software_transcode_policy(), &one_target(unbound_file))
        .await
        .unwrap_err();

    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(
        error
            .to_string()
            .contains("software transcode profiles require an unbound ffmpeg worker"),
        "{error}"
    );
}

/// Place a worker on a node without binding it to that node's active
/// incarnation — the state a non-agent registration leaves behind.
async fn attach_worker_to_node(cp: &crate::ControlPlane, worker_id: WorkerId, node_id: NodeId) {
    sqlx::query("UPDATE workers SET node_id = ?2, node_incarnation_id = NULL WHERE id = ?1")
        .bind(i64::try_from(worker_id.0).unwrap())
        .bind(i64::try_from(node_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

/// A software HEVC policy carrying no `requires_tools` metadata — the shape
/// `seed_transcode_policy` builds for the chaos-e2e suite.
fn software_transcode_policy() -> CompiledPolicy {
    compile_policy(
        "policy \"software-hevc\" { phase encode { transcode video to hevc { \
         encoder: libx265 crf: 23 preset: medium } } }",
    )
    .unwrap()
    .policy
}

/// A VAAPI profile needs a live device that probed `hevc_vaapi`.
/// A software worker cannot substitute — that is the fallback issue #409 forbids —
/// and neither can a VAAPI device whose driver build never proved the encoder, which
/// on the acceptance host is what stock `mesa-dri-drivers` looks like (ADR 0052 §2).
#[tokio::test]
async fn a_vaapi_transcode_requires_a_proven_hevc_vaapi_descriptor() {
    let (cp, _tmp) = cp().await;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let software = register_transcode_worker(
        &cp,
        "local-ffmpeg-software",
        &operation,
        Vec::new(),
        json!({}),
        1,
    )
    .await;
    // Proven for AV1 only, exactly what the stock Mesa driver build advertises.
    let av1_only = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi",
        &operation,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        vaapi_accelerator_extra(&["av1_vaapi"], &["hevc"]),
        2,
    )
    .await;
    let policy = vaapi_policy("");

    let error = preflight_video_hardware_for_test(&cp, &policy, &[&software, &av1_only])
        .await
        .unwrap_err();

    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(
        error
            .to_string()
            .contains("hevc_vaapi profiles require a live VAAPI-bound ffmpeg worker"),
        "{error}"
    );

    let proven = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi-hevc",
        &operation,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        vaapi_accelerator_extra(&["hevc_vaapi"], &["hevc"]),
        2,
    )
    .await;
    preflight_video_hardware_for_test(&cp, &policy, &[&software, &proven])
        .await
        .unwrap();
}

/// A legacy declaration proves only 8-bit; 10-bit proof must belong to the live owner.
#[tokio::test]
async fn vaapi_ten_bit_preflight_requires_owner_encode_format_proof() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "vaapi-format-owner",
        &[("ffmpeg", &[OperationKind::TranscodeVideo])],
    )
    .await;
    let file_version_id = owned_root_with_file(&cp, owner.node_id).await;
    let mut legacy = vaapi_accelerator_extra(&["hevc_vaapi"], &["hevc"]);
    cp.record_capability(NewCapability {
        worker_id: owner.workers[0].worker_id,
        operation: TicketOperation::from(OperationKind::TranscodeVideo),
        codecs: Vec::new(),
        hardware: vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        artifact_access: vec![ArtifactAccessMode::SharedMount.as_str().to_owned()],
        extra: legacy.clone(),
    })
    .await
    .unwrap();
    for settings in ["", " pixel_format: nv12 codec_profile: main"] {
        cp.preflight_policy_tools(&mut vaapi_policy(settings), &one_target(file_version_id))
            .await
            .unwrap();
    }
    let ten_bit = " pixel_format: p010 codec_profile: main10";
    let mut ten_bit_policy = vaapi_policy(ten_bit);
    crate::cases::policy::plans::resolve_profiles_in_policy(&cp, &mut ten_bit_policy)
        .await
        .unwrap();
    let error = cp
        .preflight_policy_tools(&mut ten_bit_policy, &one_target(file_version_id))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(error.to_string().contains("VAAPI-bound"), "{error}");
    assert!(error.to_string().contains("p010"), "{error}");
    let mut mixed = ten_bit_policy.clone();
    mixed.phases.extend(vaapi_policy("").phases);
    assert!(
        cp.preflight_policy_tools(&mut mixed, &one_target(file_version_id))
            .await
            .is_err()
    );

    legacy["accelerator"]["encode_pixel_formats"] = json!(["nv12", "p010"]);
    // A proven candidate outside the owner's live set must not clear the finding.
    let _other = register_transcode_worker(
        &cp,
        "local-ffmpeg-other-proven-vaapi",
        &TicketOperation::from(OperationKind::TranscodeVideo),
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        legacy.clone(),
        2,
    )
    .await;
    assert!(
        cp.preflight_policy_tools(&mut ten_bit_policy, &one_target(file_version_id))
            .await
            .is_err()
    );
    let proven_file = activate_accelerated_owner_with_file(
        &cp,
        "vaapi-proven-owner",
        serde_json::from_value(legacy["accelerator"].clone()).unwrap(),
    )
    .await;
    for mut policy in [ten_bit_policy, mixed] {
        cp.preflight_policy_tools(&mut policy, &one_target(proven_file))
            .await
            .unwrap();
    }
}

/// Separate profiles may use different devices, but one profile's proof cannot be split.
#[tokio::test]
async fn vaapi_preflight_keeps_decode_and_encode_format_proof_paired() {
    let (cp, _tmp) = cp().await;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let eight_bit = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi-eight-bit",
        &operation,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        vaapi_accelerator_extra(&["hevc_vaapi"], &["hevc"]),
        2,
    )
    .await;
    let mut extra = vaapi_accelerator_extra(&["hevc_vaapi"], &[]);
    extra["accelerator"]["pci_address"] = json!("0000:f5:00.0");
    extra["accelerator"]["encode_pixel_formats"] = json!(["nv12", "p010"]);
    let ten_bit = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi-ten-bit",
        &operation,
        vec!["vaapi:pci-0000:f5:00.0".to_owned()],
        extra,
        2,
    )
    .await;
    let workers = [&eight_bit, &ten_bit];
    let mut mixed = vaapi_policy(" decode: vaapi");
    mixed
        .phases
        .extend(vaapi_policy(" pixel_format: p010 codec_profile: main10").phases);
    preflight_video_hardware_for_test(&cp, &mixed, &workers)
        .await
        .unwrap();
    mixed.phases.reverse();
    preflight_video_hardware_for_test(&cp, &mixed, &workers)
        .await
        .unwrap();

    let combined = vaapi_policy(" pixel_format: p010 codec_profile: main10 decode: vaapi");
    let error = preflight_video_hardware_for_test(&cp, &combined, &workers)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("p010"), "{error}");
    assert!(error.to_string().contains("VAAPI decoder"), "{error}");
}

/// A `vaapi`-decode profile needs the device to have probed a decoder as well as the
/// encoder. Exact source-codec compatibility stays per-file; preflight only refuses a
/// device that proved no decoder at all.
#[tokio::test]
async fn a_vaapi_decode_policy_requires_at_least_one_probed_vaapi_decoder() {
    let (cp, _tmp) = cp().await;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let no_decoders = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi",
        &operation,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        vaapi_accelerator_extra(&["hevc_vaapi"], &[]),
        2,
    )
    .await;
    let policy = vaapi_policy(" decode: vaapi");

    let error = preflight_video_hardware_for_test(&cp, &policy, &[&no_decoders])
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("with at least one probed VAAPI decoder"),
        "{error}"
    );

    // The same policy passes once a device has proven a decoder, so the gate is the
    // decoder list and not the decode clause itself.
    let with_decoders = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi-decode",
        &operation,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        vaapi_accelerator_extra(&["hevc_vaapi"], &["h264", "hevc", "av1"]),
        2,
    )
    .await;
    preflight_video_hardware_for_test(&cp, &policy, &[&with_decoders])
        .await
        .unwrap();
}

/// ADR 0049 §6 again, for the case a rolling upgrade actually produces: a worker
/// advertising a backend tag this build has never heard of. Parsing it is an error,
/// and letting that error escape would turn one unknown worker into a job-fatal
/// failure for every policy on the fleet. It must instead contribute no
/// availability, so a healthy sibling still satisfies the policy.
#[tokio::test]
async fn an_unreadable_descriptor_on_one_worker_does_not_fail_the_whole_fleet() {
    let (cp, _tmp) = cp().await;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let from_the_future = register_transcode_worker(
        &cp,
        "local-ffmpeg-unknown",
        &operation,
        vec!["qsv:pci-0000:00:02.0".to_owned()],
        json!({ "accelerator": { "backend": "qsv", "device": "/dev/dri/renderD128" } }),
        2,
    )
    .await;
    let policy = vaapi_policy("");

    // Alone, the unreadable worker leaves VAAPI unavailable — a clear preflight
    // message, not a repository error.
    let error = preflight_video_hardware_for_test(&cp, &policy, &[&from_the_future])
        .await
        .unwrap_err();
    assert!(
        matches!(error, VoomError::PolicyExecution(_)),
        "expected a preflight failure, got: {error}"
    );

    // Beside a healthy VAAPI worker, the policy passes: the unknown worker did not
    // poison the projection.
    let healthy = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi",
        &operation,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        vaapi_accelerator_extra(&["hevc_vaapi"], &["h264", "hevc"]),
        2,
    )
    .await;
    preflight_video_hardware_for_test(&cp, &policy, &[&from_the_future, &healthy])
        .await
        .unwrap();
}

/// A host may run a software worker beside a VAAPI-bound one. ADR 0049 §6 forbids
/// an error escaping candidate projection, so the VAAPI worker's descriptor must
/// not decide whether a software profile can be scheduled: preflight has to keep
/// observing the software worker and pass.
#[tokio::test]
async fn a_live_vaapi_worker_does_not_break_software_profile_preflight() {
    let (cp, _tmp) = cp().await;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let software = register_transcode_worker(
        &cp,
        "local-ffmpeg-software",
        &operation,
        Vec::new(),
        json!({}),
        1,
    )
    .await;
    let vaapi = register_transcode_worker(
        &cp,
        "local-ffmpeg-vaapi",
        &operation,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()],
        vaapi_accelerator_extra(&["hevc_vaapi"], &["hevc"]),
        2,
    )
    .await;
    let policy = compile_policy(
        "policy \"software\" { \
         metadata { requires_tools: [ffmpeg] } \
         phase encode { transcode video to hevc { \
         encoder: libx265 crf: 23 preset: medium } } }",
    )
    .unwrap()
    .policy;

    preflight_video_hardware_for_test(&cp, &policy, &[&software, &vaapi])
        .await
        .unwrap();
}

#[tokio::test]
async fn nvidia_decode_profile_requires_an_advertised_cuvid_decoder() {
    let (cp, _tmp) = cp().await;
    let worker = cp
        .register_supervisor_worker(NewWorker {
            name: "local-ffmpeg-gpu".to_owned(),
            kind: WorkerKind::Local,
            registered_at: cp.clock().now(),
            node_id: None,
        })
        .await
        .unwrap();
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let hardware_token = "nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    cp.record_capability(NewCapability {
        worker_id: worker.id,
        operation: operation.clone(),
        codecs: Vec::new(),
        hardware: vec![hardware_token.to_owned()],
        artifact_access: Vec::new(),
        extra: json!({
            "accelerator": {
                "backend": "nvidia",
                "hardware_token": hardware_token,
                "device_uuid": "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "device_name": "Test GPU",
                "driver_version": "595.80",
                "encoders": ["hevc_nvenc"],
                "decoders": [],
                "max_sessions": 2
            }
        }),
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: worker.id,
        can_execute: vec![operation],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: json!({"transcode_video": 2}),
    })
    .await
    .unwrap();
    let policy = compile_policy(
        "policy \"gpu-decode\" { \
         metadata { requires_tools: [ffmpeg] } \
         phase encode { transcode video to hevc { \
         encoder: hevc_nvenc cq: 23 preset: p4 decode: nvidia } } }",
    )
    .unwrap()
    .policy;

    let error = preflight_video_hardware_for_test(&cp, &policy, &[&worker])
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("with at least one advertised CUVID decoder")
    );
}

fn vaapi_policy(extra_settings: &str) -> CompiledPolicy {
    compile_policy(&format!(
        "policy \"vaapi\" {{ \
         metadata {{ requires_tools: [ffmpeg] }} \
         phase encode {{ transcode video to hevc {{ \
         encoder: hevc_vaapi qp: 24{extra_settings} }} }} }}"
    ))
    .unwrap()
    .policy
}

/// Registers one live `transcode_video` provider, so a test can describe a
/// whole host by listing workers.
async fn register_transcode_worker(
    cp: &crate::ControlPlane,
    name: &str,
    operation: &TicketOperation,
    hardware: Vec<String>,
    extra: serde_json::Value,
    max_parallel: u32,
) -> voom_store::repo::execution::workers::Worker {
    let worker = cp
        .register_supervisor_worker(NewWorker {
            name: name.to_owned(),
            kind: WorkerKind::Local,
            registered_at: cp.clock().now(),
            node_id: None,
        })
        .await
        .unwrap();
    cp.record_capability(NewCapability {
        worker_id: worker.id,
        operation: operation.clone(),
        codecs: Vec::new(),
        hardware,
        artifact_access: Vec::new(),
        extra,
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: worker.id,
        can_execute: vec![operation.clone()],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: json!({operation.as_str(): max_parallel}),
    })
    .await
    .unwrap();
    worker
}

async fn preflight_video_hardware_for_test(
    cp: &crate::ControlPlane,
    policy: &CompiledPolicy,
    workers: &[&voom_store::repo::execution::workers::Worker],
) -> Result<(), VoomError> {
    let live_worker_ids = workers.iter().map(|worker| worker.id).collect();
    let owners = std::collections::BTreeMap::from([(
        NodeId(1),
        super::OwnerWorkerSet {
            node_name: "hardware-test-owner".to_owned(),
            live_worker_ids,
            unready_reason: None,
        },
    )]);
    let requirements = super::policy_video_backend_requirements(policy)?;
    cp.preflight_video_hardware(&policy.slug, &requirements, &owners)
        .await
}

/// The `backend`-tagged extras a VAAPI-bound worker stores, per ADR 0052 §1: the
/// device is named by PCI address and carries no `hardware_token` field.
fn vaapi_accelerator_extra(encoders: &[&str], decoders: &[&str]) -> serde_json::Value {
    json!({
        "accelerator": {
            "backend": "vaapi",
            "pci_address": "0000:f4:00.0",
            "device_name": "AMD Radeon 8060S Graphics",
            "driver_version": "Mesa Gallium 26.1.5 radeonsi",
            "encoders": encoders,
            "decoders": decoders,
            "max_sessions": 2
        }
    })
}

struct ActivatedOwner {
    node_id: NodeId,
    incarnation_id: voom_core::NodeIncarnationId,
    workers: Vec<crate::cases::execution::remote_execution::ActivatedWorker>,
}

/// Register and activate a remote node through the production case functions,
/// declaring one supervised worker per `(logical_name, operations)` pair — the
/// same durable shape a real node agent's manifest produces.
async fn activate_owner_node(
    cp: &crate::ControlPlane,
    slug: &str,
    workers: &[(&str, &[OperationKind])],
) -> ActivatedOwner {
    let registered = cp
        .register_node(RegisterNodeInput {
            name: slug.to_owned(),
            kind: NodeKind::Remote,
            heartbeat_ttl_seconds: 60,
            metadata: json!({}),
        })
        .await
        .unwrap();
    let declarations = workers
        .iter()
        .map(|(logical_name, operations)| RemoteWorkerDeclaration {
            logical_name: (*logical_name).to_owned(),
            operations: (*operations).to_vec(),
            artifact_access: vec![ArtifactAccessMode::SharedMount],
            accelerator: None,
            max_parallel: 1,
        })
        .collect();
    let call = next_seq();
    let incarnation_id: voom_core::NodeIncarnationId = format!("{call:032x}").parse().unwrap();
    let token = registered.token;
    let outcome = cp
        .remote_activate(RemoteActivateInput {
            storage_roots: Vec::new(),
            max_parallel_jobs: 1,
            node_id: registered.node.id,
            token: token.clone(),
            idempotency_key: format!("activate-{slug}-{call}"),
            request_hash: format!("activation-body-{slug}-{call}"),
            incarnation_id,
            workers: declarations,
        })
        .await
        .unwrap();
    for worker in &outcome.workers {
        cp.remote_worker_readiness(RemoteWorkerReadinessInput {
            node_id: registered.node.id,
            token: token.clone(),
            incarnation_id,
            worker_id: worker.worker_id,
            readiness: WorkerReadiness::Ready,
            quality_metrics: Vec::new(),
            scorers: Vec::new(),
        })
        .await
        .unwrap();
    }
    ActivatedOwner {
        node_id: registered.node.id,
        incarnation_id: outcome.incarnation_id,
        workers: outcome.workers,
    }
}

async fn activate_accelerated_owner_with_file(
    cp: &crate::ControlPlane,
    slug: &str,
    accelerator: VideoAcceleratorDescriptor,
) -> FileVersionId {
    let registered = cp
        .register_node(RegisterNodeInput {
            name: slug.to_owned(),
            kind: NodeKind::Remote,
            heartbeat_ttl_seconds: 60,
            metadata: json!({}),
        })
        .await
        .unwrap();
    let call = next_seq();
    let incarnation_id = format!("{call:032x}").parse().unwrap();
    let token = registered.token;
    let activation = cp
        .remote_activate(RemoteActivateInput {
            storage_roots: Vec::new(),
            max_parallel_jobs: 1,
            node_id: registered.node.id,
            token: token.clone(),
            idempotency_key: format!("activate-{slug}-{call}"),
            request_hash: format!("activate-{slug}-{call}-body"),
            incarnation_id,
            workers: vec![RemoteWorkerDeclaration {
                logical_name: "ffmpeg".to_owned(),
                operations: vec![OperationKind::TranscodeVideo],
                artifact_access: vec![ArtifactAccessMode::SharedMount],
                accelerator: Some(accelerator),
                max_parallel: 2,
            }],
        })
        .await
        .unwrap();
    cp.remote_worker_readiness(RemoteWorkerReadinessInput {
        node_id: registered.node.id,
        token,
        incarnation_id,
        worker_id: activation.workers[0].worker_id,
        readiness: WorkerReadiness::Ready,
        quality_metrics: Vec::new(),
        scorers: Vec::new(),
    })
    .await
    .unwrap();
    owned_root_with_file(cp, registered.node.id).await
}

/// Create a library, an active root owned by `owner`, and one ingested file
/// version with a live rooted location on that root.
async fn owned_root_with_file(cp: &crate::ControlPlane, owner: NodeId) -> FileVersionId {
    let call = next_seq();
    let slug = format!("tool-owner-{call}");
    let lib = cp
        .create_library(NewLibrary {
            slug: slug.clone(),
            display_name: slug.clone(),
            media_kind: LibraryMediaKind::Movie,
            description: None,
            enabled: true,
        })
        .await
        .unwrap();
    let root = cp
        .create_library_root(NewLibraryRoot {
            library_id: lib.id,
            owner_node_id: owner,
            provider_kind: voom_core::StorageProviderKind::LocalFilesystem,
            provider_locator: voom_core::ProviderLocator::new(format!("/media/{slug}")).unwrap(),
            display_locator: format!("/media/{slug}"),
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
    cp.activate_library_root(root.id, format!("test:{call}"))
        .await
        .unwrap();
    match cp
        .record_discovered_file(
            DiscoveredFile {
                storage_root_id: root.id,
                provider_relative_locator: voom_store::test_support::test_relative_locator(
                    "movie.mp4",
                ),
                content_hash: format!("hash-{call}"),
                size_bytes: 1024,
                observed_at: T0,
                proof: None,
            },
            None,
        )
        .await
        .unwrap()
    {
        IngestOutcome::NewFileAsset {
            file_version_id, ..
        } => file_version_id,
        other @ IngestOutcome::AliasAttached { .. } => {
            panic!("expected new file asset, got {other:?}")
        }
    }
}

async fn root_id_for_file(cp: &crate::ControlPlane, file_version_id: FileVersionId) -> i64 {
    sqlx::query_scalar(
        "SELECT storage_root_id FROM file_locations WHERE file_version_id = ?1 ORDER BY id LIMIT 1",
    )
    .bind(i64::try_from(file_version_id.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap()
}

fn one_target(file_version_id: FileVersionId) -> Vec<PolicyToolTarget> {
    vec![PolicyToolTarget {
        ordinal: 0,
        file_version_id,
    }]
}

async fn set_worker_status(cp: &crate::ControlPlane, worker_id: WorkerId, status: &str) {
    let retired_at = if status == "retired" {
        "'1970-01-01T00:00:00Z'"
    } else {
        "NULL"
    };
    sqlx::query(&format!(
        "UPDATE workers SET status = ?2, retired_at = {retired_at} WHERE id = ?1"
    ))
    .bind(i64::try_from(worker_id.0).unwrap())
    .bind(status)
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

/// Remove every durable worker of one node so readiness observes a live
/// incarnation with zero registered workers.
async fn remove_node_workers(cp: &crate::ControlPlane, node_id: NodeId) {
    sqlx::query(
        "DELETE FROM worker_grants WHERE worker_id IN \
         (SELECT id FROM workers WHERE node_id = ?1)",
    )
    .bind(i64::try_from(node_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query(
        "DELETE FROM worker_capabilities WHERE worker_id IN \
         (SELECT id FROM workers WHERE node_id = ?1)",
    )
    .bind(i64::try_from(node_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query("DELETE FROM workers WHERE node_id = ?1")
        .bind(i64::try_from(node_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

async fn delete_worker_grants(cp: &crate::ControlPlane, worker_id: WorkerId) {
    sqlx::query("DELETE FROM worker_grants WHERE worker_id = ?")
        .bind(i64::try_from(worker_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

async fn delete_worker_capabilities(cp: &crate::ControlPlane, worker_id: WorkerId) {
    sqlx::query("DELETE FROM worker_capabilities WHERE worker_id = ?")
        .bind(i64::try_from(worker_id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

fn policy_requiring(tools: &[&str]) -> CompiledPolicy {
    let tools = tools.join(", ");
    compile_policy(&format!(
        "policy \"published\" {{ metadata {{ requires_tools: [{tools}] }} phase inspect {{}} }}"
    ))
    .unwrap()
    .policy
}

#[tokio::test]
async fn unavailable_targets_are_reported_in_target_order_before_tool_observation() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "ordered-owner",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    let owned = owned_root_with_file(&cp, owner.node_id).await;
    let target = |ordinal, file_version_id| PolicyToolTarget {
        ordinal,
        file_version_id,
    };

    let error = cp
        .preflight_policy_tools(
            &mut policy_requiring(&["ffmpeg"]),
            &[
                target(7, FileVersionId(424_242)),
                target(5, owned),
                target(3, FileVersionId(424_243)),
            ],
        )
        .await
        .unwrap_err();

    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    let message = error.to_string();
    let seven = message.find("target 7").unwrap();
    let three = message.find("target 3").unwrap();
    let tools = message.find("ffmpeg on node \"ordered-owner\"").unwrap();
    assert!(seven < three && three < tools, "{message}");
    assert!(!message.contains("target 5"), "{message}");
}

/// Owner resolution costs the same number of statements for 2 targets as for 8
/// (#1037).
#[tokio::test]
async fn target_owner_resolution_does_not_grow_with_target_count() {
    let mut counts = Vec::new();
    for targets in [2_usize, 8] {
        let (cp, _tmp, gate) = crate::query_counter::cp_with_statement_events().await;
        let owner = activate_owner_node(
            &cp,
            "counted-owner",
            &[("scanner", &[OperationKind::ScanLibrary])],
        )
        .await;
        let mut stored = Vec::new();
        for ordinal in 0..targets {
            stored.push(PolicyToolTarget {
                ordinal: u32::try_from(ordinal).unwrap(),
                file_version_id: owned_root_with_file(&cp, owner.node_id).await,
            });
        }
        let (owners, count) =
            crate::query_counter::count_statements(&gate, cp.resolve_target_owners(&stored)).await;
        let owners = owners.unwrap();
        assert!(
            owners
                .iter()
                .all(|o| matches!(o, super::TargetOwner::Owned(id) if *id == owner.node_id))
        );
        assert_eq!(owners.len(), targets);
        counts.push(count);
    }
    assert_eq!(counts[0], counts[1]);
    assert_eq!(counts[0], 2, "one location read and one root resolution");
}

#[tokio::test]
async fn targets_sharing_one_file_version_resolve_to_the_same_owner() {
    let (cp, _tmp) = cp().await;
    let owner = activate_owner_node(
        &cp,
        "shared-version-owner",
        &[("scanner", &[OperationKind::ScanLibrary])],
    )
    .await;
    let file = owned_root_with_file(&cp, owner.node_id).await;
    let targets: Vec<_> = (0..2)
        .map(|ordinal| PolicyToolTarget {
            ordinal,
            file_version_id: file,
        })
        .collect();

    let owners = cp.resolve_target_owners(&targets).await.unwrap();

    assert!(
        owners
            .iter()
            .all(|o| matches!(o, super::TargetOwner::Owned(id) if *id == owner.node_id))
    );
    assert_eq!(owners.len(), 2);
}

#[tokio::test]
async fn nvidia_ten_bit_profile_requires_a_proven_ten_bit_encode() {
    let (cp, _tmp) = cp().await;
    let uuid = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let token = format!("nvidia:{uuid}");
    let mut extra = json!({"accelerator": {
        "backend": "nvidia", "hardware_token": token, "device_uuid": uuid,
        "device_name": "Test GPU", "driver_version": "595.80",
        "encoders": ["hevc_nvenc"], "decoders": [], "max_sessions": 2
    }});
    let policy = compile_policy(
        "policy \"ten-bit\" { \
         metadata { requires_tools: [ffmpeg] } \
         phase encode { transcode video to hevc { \
         encoder: hevc_nvenc cq: 23 preset: p4 pixel_format: yuv420p10le } } }",
    )
    .unwrap()
    .policy;
    let operation = TicketOperation::from(OperationKind::TranscodeVideo);
    let hardware = vec![token.clone()];
    let unproven = register_transcode_worker(
        &cp,
        "local-ffmpeg-nvidia-eight-bit",
        &operation,
        hardware.clone(),
        extra.clone(),
        2,
    )
    .await;
    let error = preflight_video_hardware_for_test(&cp, &policy, &[&unproven])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("yuv420p10le"), "{error}");

    extra["accelerator"]["encode_pixel_formats"] = json!(["yuv420p", "yuv420p10le"]);
    let proven = register_transcode_worker(
        &cp,
        "local-ffmpeg-nvidia-ten-bit",
        &operation,
        hardware,
        extra,
        2,
    )
    .await;
    preflight_video_hardware_for_test(&cp, &policy, &[&proven])
        .await
        .unwrap();
}
