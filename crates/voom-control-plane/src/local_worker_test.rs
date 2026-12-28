//! Unit coverage for the pure [`LocalWorkerKind`] mappings. The full
//! register -> spawn -> record -> retire lifecycle (which needs the bundled
//! worker binary built as a sibling) lives in
//! `tests/flows/local_worker_lifecycle.rs`.

use std::net::SocketAddr;
use std::time::Duration;

use super::{
    LocalVideoAcceleratorConfig, LocalWorkerKind, NVIDIA_STARTUP_TIMEOUT, NvidiaLocalWorkerConfig,
    READINESS_LIMIT_BYTES, ResolvedLocalVideoAcceleratorConfig, STARTUP_TIMEOUT,
    UNRECORDED_ENDPOINT_GRACE, VAAPI_STARTUP_TIMEOUT, VIDEOTOOLBOX_STARTUP_TIMEOUT,
    VaapiLocalWorkerConfig, VideoToolboxLocalWorkerConfig, is_full_nvidia_uuid, parse_bound_line,
    parse_ioreg_platform_uuid, platform_resource_id, validate_bound_accelerator,
    validate_local_worker_config,
};
#[cfg(target_os = "linux")]
use super::{kill_and_wait, process_group_has_members, signal_process_group};
use crate::ControlPlane;
use voom_core::{OperationKind, TicketOperation, WorkerId, WorkerKind, WorkerStatus};
use voom_store::repo::execution::workers::{NewWorker, Worker};
use voom_worker_protocol::{
    LocalWorkerBound, NvidiaVideoAcceleratorDescriptor, VaapiVideoAcceleratorDescriptor,
    VideoAcceleratorDescriptor,
};

#[test]
fn ffmpeg_maps_binary_name_and_operations() {
    assert_eq!(LocalWorkerKind::Ffmpeg.binary(), "voom-ffmpeg-worker");
    assert_eq!(LocalWorkerKind::Ffmpeg.base_name(), "local-ffmpeg");
    assert_eq!(
        LocalWorkerKind::Ffmpeg.operations(),
        &[
            OperationKind::TranscodeVideo,
            OperationKind::TranscodeAudio,
            OperationKind::ExtractAudio,
        ]
    );
}

#[tokio::test]
async fn bundled_kinds_record_exact_operation_capabilities_and_grants() {
    let (cp, _tmp) = crate::cases::cp().await;
    let cases: [(LocalWorkerKind, &str, &[&str]); 2] = [
        (
            LocalWorkerKind::Ffmpeg,
            "durable-ffmpeg-operations",
            &["transcode_video", "transcode_audio", "extract_audio"],
        ),
        (
            LocalWorkerKind::Mkvtoolnix,
            "durable-mkvtoolnix-operations",
            &["remux"],
        ),
    ];

    for (kind, name, expected_operations) in cases {
        let worker = cp
            .register_worker(crate::cases::workers::RegisterWorkerInput {
                name: name.to_owned(),
                kind: voom_core::WorkerKind::Local,
            })
            .await
            .unwrap();
        cp.record_local_worker_registry(
            kind,
            worker.id,
            "s3cret",
            "127.0.0.1:9000".parse().unwrap(),
            None,
            &[],
        )
        .await
        .unwrap();

        let capability_operations: Vec<String> = sqlx::query_scalar(
            "SELECT operation FROM worker_capabilities WHERE worker_id = ? ORDER BY id",
        )
        .bind(i64::try_from(worker.id.0).unwrap())
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap();
        let (can_execute, max_parallel): (String, String) = sqlx::query_as(
            "SELECT can_execute, max_parallel FROM worker_grants WHERE worker_id = ?",
        )
        .bind(i64::try_from(worker.id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
        let can_execute: serde_json::Value = serde_json::from_str(&can_execute).unwrap();
        let max_parallel: serde_json::Value = serde_json::from_str(&max_parallel).unwrap();
        let expected_max_parallel = expected_operations
            .iter()
            .map(|operation| ((*operation).to_owned(), serde_json::json!(1)))
            .collect::<serde_json::Map<_, _>>();

        assert_eq!(capability_operations, expected_operations);
        assert_eq!(can_execute, serde_json::json!(expected_operations));
        assert_eq!(
            max_parallel,
            serde_json::Value::Object(expected_max_parallel)
        );
    }
}

fn nvidia_config(device_uuid: &str, max_sessions: u32) -> LocalVideoAcceleratorConfig {
    LocalVideoAcceleratorConfig::Nvidia(NvidiaLocalWorkerConfig {
        device_uuid: device_uuid.to_owned(),
        max_sessions,
    })
}

fn vaapi_config(pci_address: &str, max_sessions: u32) -> LocalVideoAcceleratorConfig {
    LocalVideoAcceleratorConfig::Vaapi(VaapiLocalWorkerConfig {
        pci_address: pci_address.to_owned(),
        max_sessions,
    })
}

/// The token is derived from the *resolved* config, because `VideoToolbox` cannot
/// produce one until it has queried the platform for its resource id.
fn resolved_nvidia(device_uuid: &str, max_sessions: u32) -> ResolvedLocalVideoAcceleratorConfig {
    ResolvedLocalVideoAcceleratorConfig::Nvidia(NvidiaLocalWorkerConfig {
        device_uuid: device_uuid.to_owned(),
        max_sessions,
    })
}

fn resolved_vaapi(pci_address: &str, max_sessions: u32) -> ResolvedLocalVideoAcceleratorConfig {
    ResolvedLocalVideoAcceleratorConfig::Vaapi(VaapiLocalWorkerConfig {
        pci_address: pci_address.to_owned(),
        max_sessions,
    })
}

#[test]
fn nvidia_config_requires_ffmpeg_full_uuid_and_bounded_sessions() {
    let valid = nvidia_config("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", 16);
    assert!(validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&valid)).is_ok());
    assert!(is_full_nvidia_uuid(
        "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
    ));
    assert!(validate_local_worker_config(LocalWorkerKind::Mkvtoolnix, Some(&valid)).is_err());

    for device_uuid in ["0", "GPU-short", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"] {
        let invalid = nvidia_config(device_uuid, 1);
        assert!(validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&invalid)).is_err());
    }
    for max_sessions in [0, 17] {
        let invalid = nvidia_config("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", max_sessions);
        assert!(validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&invalid)).is_err());
    }
}

/// A VAAPI worker is configured with a PCI address, never a render-node path or
/// ordinal (ADR 0052 §1): node numbers are enumeration order and renumber, so an
/// accepted ordinal would give the worker an identity that cannot survive a
/// reboot. The session bound is ADR 0049 §3's, adopted unchanged.
#[test]
fn vaapi_config_requires_ffmpeg_a_pci_address_and_bounded_sessions() {
    let valid = vaapi_config("0000:f4:00.0", 16);
    assert!(validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&valid)).is_ok());
    assert!(validate_local_worker_config(LocalWorkerKind::Mkvtoolnix, Some(&valid)).is_err());

    for pci_address in [
        "/dev/dri/renderD128",
        "renderD128",
        "0",
        "f4:00.0",
        "0000:F4:00.0",
    ] {
        let invalid = vaapi_config(pci_address, 1);
        let error = validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&invalid))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("PCI address"),
            "`{pci_address}` must be rejected as not a PCI address: {error}"
        );
    }
    for max_sessions in [0, 17] {
        let invalid = vaapi_config("0000:f4:00.0", max_sessions);
        assert!(validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&invalid)).is_err());
    }
}

/// The hardware token is the scheduler's device match key and the accelerator
/// claim's primary key, so its shape is contract. The VAAPI descriptor carries no
/// token field of its own, so it is derived here from the PCI address; keeping the
/// `<backend>:<identity>` shape means one claim table serves both backends.
#[test]
fn accelerator_hardware_tokens_are_derived_per_backend() {
    assert_eq!(
        resolved_nvidia("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", 1).hardware_token(),
        "nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
    );
    assert_eq!(
        resolved_vaapi("0000:f4:00.0", 1).hardware_token(),
        "vaapi:pci-0000:f4:00.0"
    );
}

/// Every party that spells the VAAPI device token must spell it identically, and
/// nothing else pins that. The supervisor writes it into the accelerator claim and the
/// capability's `hardware` column; the scheduler derives it from the stored descriptor
/// to match a candidate and to build the assignment; the worker derives it again to
/// check the assignment names the device it bound. The capacity SQL groups on that
/// exact string (`json_extract(hardware,'$[0]')`), so a one-character divergence does
/// not fail loudly — the device silently stops matching and never receives work.
#[test]
fn every_party_derives_one_identical_vaapi_device_token() {
    let pci_address = "0000:f4:00.0";

    let supervisor = resolved_vaapi(pci_address, 1).hardware_token();
    let scheduler = VideoAcceleratorDescriptor::Vaapi(vaapi_descriptor()).hardware_token();
    let worker = voom_worker_protocol::vaapi_hardware_token(pci_address);

    assert_eq!(supervisor, worker, "supervisor claim key vs worker check");
    assert_eq!(scheduler, worker, "scheduler match key vs worker check");
    assert_eq!(worker, "vaapi:pci-0000:f4:00.0");
    assert_eq!(
        vaapi_descriptor().pci_address,
        pci_address,
        "the fixtures must describe the same device for the equality to mean anything"
    );
}

fn nvidia_descriptor() -> NvidiaVideoAcceleratorDescriptor {
    NvidiaVideoAcceleratorDescriptor {
        hardware_token: "nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        device_uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        device_name: "RTX A6000".to_owned(),
        driver_version: "595.80".to_owned(),
        encoders: vec!["hevc_nvenc".to_owned()],
        decoders: vec!["h264_cuvid".to_owned(), "hevc_cuvid".to_owned()],
        max_sessions: 4,
        encode_pixel_formats: vec!["yuv420p".to_owned()],
    }
}

fn vaapi_descriptor() -> VaapiVideoAcceleratorDescriptor {
    VaapiVideoAcceleratorDescriptor {
        pci_address: "0000:f4:00.0".to_owned(),
        device_name: "AMD Radeon 8060S Graphics".to_owned(),
        driver_version: "Mesa Gallium driver 26.1.5".to_owned(),
        encoders: vec!["hevc_vaapi".to_owned()],
        decoders: vec!["h264".to_owned(), "hevc".to_owned(), "av1".to_owned()],
        max_sessions: 2,
        encode_pixel_formats: vec!["nv12".to_owned()],
    }
}

/// A worker that bound a device the supervisor did not configure has bound
/// hardware nobody asked for, whichever backend it is. Recording it would
/// register a capability the scheduler cannot honor against a claim the
/// supervisor does not hold, so startup must fail rather than absorb it.
#[test]
fn bound_accelerator_must_match_the_configured_device() {
    let nvidia = VideoAcceleratorDescriptor::Nvidia(nvidia_descriptor());
    let vaapi = VideoAcceleratorDescriptor::Vaapi(vaapi_descriptor());
    let nvidia_configured = resolved_nvidia("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", 4);
    let vaapi_configured = resolved_vaapi("0000:f4:00.0", 2);

    assert!(validate_bound_accelerator(None, None).is_ok());
    assert!(validate_bound_accelerator(Some(&nvidia), Some(&nvidia_configured)).is_ok());
    assert!(validate_bound_accelerator(Some(&vaapi), Some(&vaapi_configured)).is_ok());

    let error = validate_bound_accelerator(Some(&vaapi), Some(&nvidia_configured)).unwrap_err();
    assert!(
        error.to_string().contains("0000:f4:00.0"),
        "the diagnostic must name the device the worker bound: {error}"
    );
    assert!(validate_bound_accelerator(Some(&nvidia), Some(&vaapi_configured)).is_err());
    assert!(validate_bound_accelerator(Some(&vaapi), None).is_err());
    assert!(validate_bound_accelerator(None, Some(&vaapi_configured)).is_err());

    let wrong_device = resolved_vaapi("0000:aa:00.0", 2);
    assert!(validate_bound_accelerator(Some(&vaapi), Some(&wrong_device)).is_err());
    let wrong_capacity = resolved_vaapi("0000:f4:00.0", 3);
    assert!(validate_bound_accelerator(Some(&vaapi), Some(&wrong_capacity)).is_err());
}

#[test]
fn local_readiness_rejects_oversized_lines_and_invalid_descriptors() {
    let oversized = vec![b'x'; READINESS_LIMIT_BYTES + 1];
    let error = parse_bound_line(&oversized).unwrap_err();
    assert!(error.to_string().contains("exceeds"), "{error}");

    let mut descriptor = nvidia_descriptor();
    descriptor.device_name = "x".repeat(257);
    let bound = LocalWorkerBound {
        addr: "127.0.0.1:9000".parse().unwrap(),
        accelerator: Some(VideoAcceleratorDescriptor::Nvidia(descriptor)),
        quality_metrics: Vec::new(),
        scorers: Vec::new(),
    };
    let line = format!("BOUND {}", serde_json::to_string(&bound).unwrap());
    let error = parse_bound_line(line.as_bytes()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid accelerator readiness metadata"),
        "{error}"
    );
}

/// Retyping `LocalWorkerBound.accelerator` must not disturb what the NVIDIA path
/// writes durably: the capability's `extra.accelerator` stays the NVIDIA descriptor
/// that `video_hardware::historical_accelerator_descriptor` reads, the
/// hardware token stays the scheduler's match key, and `max_parallel` for
/// `transcode_video` stays the device's `max_sessions`.
#[tokio::test]
async fn nvidia_capability_records_the_tagged_descriptor_token_and_capacity() {
    let (cp, _tmp) = crate::cases::cp().await;
    let worker = cp
        .register_worker(crate::cases::workers::RegisterWorkerInput {
            name: "accelerator-descriptor-fixture".to_owned(),
            kind: voom_core::WorkerKind::Local,
        })
        .await
        .unwrap();
    let descriptor = nvidia_descriptor();

    cp.record_local_worker_registry(
        LocalWorkerKind::Ffmpeg,
        worker.id,
        "s3cret",
        "127.0.0.1:9000".parse().unwrap(),
        Some(&VideoAcceleratorDescriptor::Nvidia(descriptor.clone())),
        &[],
    )
    .await
    .unwrap();

    let capabilities = cp
        .workers()
        .operation_capability_history(&TicketOperation::new("transcode_video").unwrap())
        .await
        .unwrap();
    let capability = capabilities
        .iter()
        .find(|capability| capability.worker_id == worker.id)
        .unwrap();
    assert_eq!(
        capability.extra.get("accelerator").unwrap(),
        &serde_json::to_value(VideoAcceleratorDescriptor::Nvidia(descriptor.clone())).unwrap(),
        "the stored value is the tagged enum, not the bare NVIDIA struct"
    );
    assert_eq!(
        capability.extra["accelerator"]["backend"], "nvidia",
        "every durable descriptor carries its backend tag; migration 0031 backfilled \
         the pre-#411 rows, so the reader no longer guesses NVIDIA from an absent tag"
    );
    assert_eq!(
        capability.hardware,
        vec!["nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned()]
    );
    assert_eq!(
        crate::video_hardware::historical_accelerator_descriptor(capability).unwrap(),
        Some(VideoAcceleratorDescriptor::Nvidia(descriptor)),
        "a stored NVIDIA descriptor reads back as the NVIDIA variant"
    );
    for operation in ["transcode_audio", "extract_audio"] {
        let capabilities = cp
            .workers()
            .operation_capability_history(&TicketOperation::new(operation).unwrap())
            .await
            .unwrap();
        let capability = capabilities
            .iter()
            .find(|capability| capability.worker_id == worker.id)
            .unwrap();
        assert!(capability.hardware.is_empty(), "{operation}");
        assert!(capability.extra.get("accelerator").is_none(), "{operation}");
    }

    let granted: String =
        sqlx::query_scalar("SELECT max_parallel FROM worker_grants WHERE worker_id = ?")
            .bind(i64::try_from(worker.id.0).unwrap())
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    let granted: serde_json::Value = serde_json::from_str(&granted).unwrap();
    assert_eq!(granted["transcode_video"], 4);
    assert_eq!(granted["transcode_audio"], 1);
    assert_eq!(granted["extract_audio"], 1);

    let candidates = cp
        .workers()
        .operation_candidates(&TicketOperation::new("transcode_video").unwrap())
        .await
        .unwrap();
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.worker_id == worker.id)
        .unwrap();
    assert_eq!(candidate.max_parallel, 4);
}

/// The VAAPI descriptor carries no `hardware_token` field, so a stored extras
/// object cannot supply one. Per-device capacity must still resolve: a worker that
/// binds a GPU and then gets a capacity of zero never receives work, and the
/// device silently sits idle — the exact silent failure issue #409 forbids. So the
/// token comes from the capability's own `hardware` column for both backends.
///
/// The stored descriptor is `backend`-tagged for every backend: migration 0031
/// backfilled `nvidia` onto the pre-#411 rows, so a reader dispatches on the tag
/// rather than inferring NVIDIA from its absence.
#[tokio::test]
async fn vaapi_capability_records_the_tagged_descriptor_token_and_capacity() {
    let (cp, _tmp) = crate::cases::cp().await;
    let worker = cp
        .register_worker(crate::cases::workers::RegisterWorkerInput {
            name: "vaapi-descriptor-fixture".to_owned(),
            kind: voom_core::WorkerKind::Local,
        })
        .await
        .unwrap();
    let descriptor = VideoAcceleratorDescriptor::Vaapi(vaapi_descriptor());

    cp.record_local_worker_registry(
        LocalWorkerKind::Ffmpeg,
        worker.id,
        "s3cret",
        "127.0.0.1:9001".parse().unwrap(),
        Some(&descriptor),
        &[],
    )
    .await
    .unwrap();

    let capabilities = cp
        .workers()
        .operation_capability_history(&TicketOperation::new("transcode_video").unwrap())
        .await
        .unwrap();
    let capability = capabilities
        .iter()
        .find(|capability| capability.worker_id == worker.id)
        .unwrap();
    assert_eq!(
        capability.extra["accelerator"]["backend"], "vaapi",
        "a VAAPI descriptor is stored tagged so a reader can tell it from NVIDIA"
    );
    assert_eq!(
        capability.extra["accelerator"]["pci_address"],
        "0000:f4:00.0"
    );
    assert_eq!(
        capability.hardware,
        vec!["vaapi:pci-0000:f4:00.0".to_owned()]
    );

    let candidates = cp
        .workers()
        .operation_candidates(&TicketOperation::new("transcode_video").unwrap())
        .await
        .unwrap();
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.worker_id == worker.id)
        .unwrap();
    assert_eq!(
        candidate.max_parallel, 2,
        "a bound VAAPI worker must get the device's capacity, not zero"
    );
}

#[test]
fn videotoolbox_config_requires_ffmpeg_and_bounded_sessions() {
    for max_sessions in 1..=16 {
        let config = LocalVideoAcceleratorConfig::VideoToolbox(VideoToolboxLocalWorkerConfig {
            max_sessions,
        });
        assert!(validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&config)).is_ok());
        assert!(validate_local_worker_config(LocalWorkerKind::Mkvtoolnix, Some(&config)).is_err());
    }
    for max_sessions in [0, 17] {
        let config = LocalVideoAcceleratorConfig::VideoToolbox(VideoToolboxLocalWorkerConfig {
            max_sessions,
        });
        assert!(validate_local_worker_config(LocalWorkerKind::Ffmpeg, Some(&config)).is_err());
    }
}

#[test]
fn videotoolbox_startup_timeout_covers_the_preflight_budget() {
    assert_eq!(VIDEOTOOLBOX_STARTUP_TIMEOUT, Duration::from_mins(8));
}

/// The supervisor must outlast the worker's own five-minute readiness deadline, or
/// it abandons the child first and the worker's stage-naming expiry (ADR 0052 §7)
/// is never observed through `voom worker run-local --vaapi-device`.
#[test]
fn vaapi_startup_timeout_outlasts_the_worker_readiness_deadline() {
    assert_eq!(VAAPI_STARTUP_TIMEOUT, Duration::from_secs(330));
}

#[test]
fn platform_uuid_is_normalized_and_hashed_without_disclosure() {
    let raw_uuid = "e4ad1c3f-8b4a-4e4e-a9ad-9a0123456789";
    let ioreg = format!(
        "    |   \"IOPlatformUUID\" = \"{raw_uuid}\"\n    |   \"manufacturer\" = <\"Apple Inc.\">"
    );

    let normalized = parse_ioreg_platform_uuid(&ioreg).unwrap();
    let resource_id = platform_resource_id(&normalized).unwrap();

    assert_eq!(normalized, raw_uuid.to_ascii_uppercase());
    assert_eq!(resource_id.len(), 64);
    assert!(
        resource_id
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    );
    assert!(!resource_id.contains(raw_uuid));
}

#[test]
fn mkvtoolnix_maps_binary_name_and_operations() {
    assert_eq!(
        LocalWorkerKind::Mkvtoolnix.binary(),
        "voom-mkvtoolnix-worker"
    );
    assert_eq!(LocalWorkerKind::Mkvtoolnix.base_name(), "local-mkvtoolnix");
    assert_eq!(
        LocalWorkerKind::Mkvtoolnix.operations(),
        &[OperationKind::Remux]
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_startup_cleanup_terminates_the_worker_process_group() {
    use std::process::Stdio;
    use std::time::Duration;

    use tokio::process::Command;

    let mut child = Command::new("sh");
    child
        .args(["-c", "sleep 30 & wait"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = child.spawn().unwrap();
    let process_group_id = child.id().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(process_group_has_members(process_group_id).unwrap());

    kill_and_wait(&mut child).await.unwrap();

    assert!(!process_group_has_members(process_group_id).unwrap());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn signalling_a_process_group_that_already_exited_succeeds() {
    use std::process::Stdio;

    use tokio::process::Command;

    let mut child = Command::new("true");
    child.stdin(Stdio::null()).process_group(0);
    let mut child = child.spawn().unwrap();
    let process_group_id = child.id().unwrap();
    child.wait().await.unwrap();

    signal_process_group(process_group_id, "KILL")
        .await
        .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_signal_to_a_populated_process_group_is_an_error() {
    use std::process::Stdio;

    use tokio::process::Command;

    let mut child = Command::new("sleep");
    child
        .arg("30")
        .stdin(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = child.spawn().unwrap();
    let process_group_id = child.id().unwrap();

    let result = signal_process_group(process_group_id, "BOGUS").await;

    kill_and_wait(&mut child).await.unwrap();
    assert!(matches!(result, Err(voom_core::VoomError::WorkerCrash(_))));
}

async fn register_local_row(
    cp: &ControlPlane,
    kind: LocalWorkerKind,
    registered_at: time::OffsetDateTime,
    endpoint: Option<SocketAddr>,
) -> Worker {
    let worker = cp
        .register_supervisor_worker(NewWorker {
            name: format!(
                "{}-{}",
                kind.base_name(),
                crate::worker_process::random_hex_128()
            ),
            kind: WorkerKind::Local,
            registered_at,
            node_id: None,
        })
        .await
        .unwrap();
    if let Some(endpoint) = endpoint {
        cp.record_local_worker_registry(kind, worker.id, "s3cret", endpoint, None, &[])
            .await
            .unwrap();
    }
    worker
}

async fn worker_status(cp: &ControlPlane, id: WorkerId) -> WorkerStatus {
    cp.get_worker_inspection(id)
        .await
        .unwrap()
        .unwrap()
        .worker
        .status
}

/// A loopback address with nothing bound to it: bind an ephemeral port, then release it.
/// Holding the port bound without listening would refuse on Linux, but macOS drops the
/// SYN for a bound socket instead of resetting it, so the connect would time out.
fn closed_endpoint() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[tokio::test]
async fn self_heal_keeps_a_row_whose_endpoint_accepts_but_never_answers() {
    // A busy or SIGSTOPped live worker still owns its listener, so the kernel
    // accepts connections it never answers. Retiring that row makes the worker
    // undispatchable for life and fails its supervisor's shutdown (#667).
    let (cp, _tmp) = crate::cases::cp().await;
    let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let kind = LocalWorkerKind::Mkvtoolnix;
    let endpoint = Some(stalled.local_addr().unwrap());
    let worker = register_local_row(&cp, kind, cp.clock().now(), endpoint).await;

    cp.self_heal_stale_workers(kind).await.unwrap();

    assert_ne!(worker_status(&cp, worker.id).await, WorkerStatus::Retired);
}

#[tokio::test]
async fn self_heal_retires_a_row_whose_endpoint_refuses() {
    // A hard-killed supervisor's worker leaves a closed port: that row is stale
    // and must not accumulate.
    let (cp, _tmp) = crate::cases::cp().await;
    let endpoint = closed_endpoint();
    let kind = LocalWorkerKind::Mkvtoolnix;
    let worker = register_local_row(&cp, kind, cp.clock().now(), Some(endpoint)).await;

    cp.self_heal_stale_workers(kind).await.unwrap();

    assert_eq!(worker_status(&cp, worker.id).await, WorkerStatus::Retired);
}

#[tokio::test]
async fn self_heal_keeps_a_fresh_row_without_an_endpoint() {
    // A sibling between registering its row and recording its endpoint is live;
    // retiring it reproduces #667 by another path.
    let (cp, _tmp) = crate::cases::cp().await;
    let kind = LocalWorkerKind::Mkvtoolnix;
    let worker = register_local_row(&cp, kind, cp.clock().now(), None).await;

    cp.self_heal_stale_workers(kind).await.unwrap();

    assert_ne!(worker_status(&cp, worker.id).await, WorkerStatus::Retired);
}

#[tokio::test]
async fn self_heal_retires_a_row_without_an_endpoint_after_the_grace() {
    // Past every startup deadline no supervisor is still starting the row, so a
    // supervisor killed mid-startup does not leave it registered forever.
    let (cp, _tmp) = crate::cases::cp().await;
    let kind = LocalWorkerKind::Mkvtoolnix;
    let registered_at = cp.clock().now() - UNRECORDED_ENDPOINT_GRACE - Duration::from_secs(1);
    let worker = register_local_row(&cp, kind, registered_at, None).await;

    cp.self_heal_stale_workers(kind).await.unwrap();

    assert_eq!(worker_status(&cp, worker.id).await, WorkerStatus::Retired);
}

#[test]
fn unrecorded_endpoint_grace_outlasts_every_startup_timeout() {
    // The grace is only evidence of an abandoned row if every supervisor has given
    // up starting by then, with room left for its registry writes.
    let longest = [
        STARTUP_TIMEOUT,
        NVIDIA_STARTUP_TIMEOUT,
        VAAPI_STARTUP_TIMEOUT,
        VIDEOTOOLBOX_STARTUP_TIMEOUT,
    ]
    .into_iter()
    .max()
    .unwrap();
    assert!(UNRECORDED_ENDPOINT_GRACE >= longest + Duration::from_mins(5));
}

#[tokio::test]
async fn retire_unless_peer_retired_accepts_a_row_a_peer_already_retired() {
    // Two starters can both judge one stale row dead; the slower one must not
    // fail its own startup because the faster one retired the row first.
    let (cp, _tmp) = crate::cases::cp().await;
    let kind = LocalWorkerKind::Mkvtoolnix;
    let worker = register_local_row(&cp, kind, cp.clock().now(), None).await;
    let now = cp.clock().now();
    cp.retire_worker(worker.id, worker.epoch, now)
        .await
        .unwrap();

    cp.retire_unless_peer_retired(worker.id, worker.epoch, now)
        .await
        .unwrap();

    assert_eq!(worker_status(&cp, worker.id).await, WorkerStatus::Retired);
}

/// A stand-in for a bundled worker: exits when its stdin closes, like the real watchdog.
fn stdin_watchdog_worker(id: WorkerId) -> super::RunningLocalWorker {
    let mut child = tokio::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stdin = child.stdin.take();
    super::RunningLocalWorker {
        child,
        stdin,
        handle: super::LocalWorkerHandle {
            worker_id: id,
            kind: LocalWorkerKind::Mkvtoolnix,
            endpoint: closed_endpoint(),
        },
    }
}

#[tokio::test]
async fn shutdown_succeeds_when_a_peer_retired_the_row_first() {
    let (cp, _tmp) = crate::cases::cp().await;
    let worker = register_local_row(&cp, LocalWorkerKind::Mkvtoolnix, cp.clock().now(), None).await;
    let running = stdin_watchdog_worker(worker.id);
    cp.retire_worker(worker.id, worker.epoch, cp.clock().now())
        .await
        .unwrap();

    running.shutdown_and_retire(&cp).await.unwrap();

    assert_eq!(worker_status(&cp, worker.id).await, WorkerStatus::Retired);
}

#[tokio::test]
async fn shutdown_surfaces_a_missing_worker_row() {
    let (cp, _tmp) = crate::cases::cp().await;
    let running = stdin_watchdog_worker(WorkerId(u64::MAX >> 2));

    let err = running.shutdown_and_retire(&cp).await.unwrap_err();

    assert!(matches!(err, voom_core::VoomError::NotFound(_)), "{err}");
}

#[tokio::test]
async fn retire_unless_peer_retired_surfaces_a_conflict_on_a_live_row() {
    let (cp, _tmp) = crate::cases::cp().await;
    let worker = register_local_row(&cp, LocalWorkerKind::Mkvtoolnix, cp.clock().now(), None).await;

    let err = cp
        .retire_unless_peer_retired(worker.id, worker.epoch + 1, cp.clock().now())
        .await
        .unwrap_err();

    assert!(matches!(err, voom_core::VoomError::Conflict(_)), "{err}");
    assert_eq!(
        worker_status(&cp, worker.id).await,
        WorkerStatus::Registered
    );
}

#[tokio::test]
async fn invalid_local_media_profile_precedes_self_heal_and_registration() {
    const CHILD: &str = "VOOM_TEST_LOCAL_PROFILE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for scenario in ["invalid", "inherited-accelerator"] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
            .args(["--exact", "local_worker::tests::invalid_local_media_profile_precedes_self_heal_and_registration", "--nocapture"])
            .env(CHILD, scenario).env("VOOM_FFMPEG_PROFILE", "invalid").env("VOOM_FFPROBE_PROFILE", "native")
            .env_remove("VOOM_NVIDIA_DEVICE").env_remove("VOOM_VAAPI_DEVICE").env_remove("VOOM_VIDEOTOOLBOX_RESOURCE_ID");
            if scenario == "inherited-accelerator" {
                command
                    .env("VOOM_FFMPEG_PROFILE", "native")
                    .env("VOOM_FFPROBE_PROFILE", "container")
                    .env(
                        "VOOM_NVIDIA_DEVICE",
                        "GPU-00000000-0000-0000-0000-000000000001",
                    );
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "isolated profile regression failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let (cp, _tmp) = crate::cases::cp().await;
    let stale = register_local_row(
        &cp,
        LocalWorkerKind::Ffmpeg,
        cp.clock().now(),
        Some(closed_endpoint()),
    )
    .await;
    let result = cp.start_local_worker(LocalWorkerKind::Ffmpeg).await;
    assert!(
        matches!(result, Err(ref error) if error.error_code() == voom_core::ErrorCode::ConfigInvalid),
        "selector must be rejected as configuration before starting a worker"
    );
    assert_ne!(
        worker_status(&cp, stale.id).await,
        WorkerStatus::Retired,
        "invalid configuration must leave a stale predecessor untouched"
    );
    assert_eq!(
        super::read_local_media_profiles(LocalWorkerKind::Mkvtoolnix).unwrap(),
        (
            voom_worker_protocol::startup::MediaToolProfile::Native,
            voom_worker_protocol::startup::MediaToolProfile::Native
        )
    );
    let profiles = (
        voom_worker_protocol::startup::MediaToolProfile::Container,
        voom_worker_protocol::startup::MediaToolProfile::Native,
    );
    assert_eq!(
        super::local_startup_timeout(LocalWorkerKind::Ffmpeg, profiles, None),
        Duration::from_secs(470)
    );
    let mut command = crate::worker_process::WorkerCommand::new("/bin/sh");
    command.args = vec![
        "-c".into(),
        r#"printf '%s\n%s\n' "$VOOM_FFMPEG_PROFILE" "$VOOM_FFPROBE_PROFILE""#.into(),
    ];
    super::configure_local_media_profiles(&mut command, profiles);
    let child = super::spawn_worker(command, WorkerId(77), "profile-fixture-secret", None).unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "container\nnative\n"
    );
}

#[test]
fn only_a_vanished_process_counts_as_exited() {
    for (code, exited) in [
        (libc::ENOENT, true),
        (libc::ESRCH, true),
        (libc::EACCES, false),
        (libc::EIO, false),
    ] {
        let error = std::io::Error::from_raw_os_error(code);
        assert_eq!(super::process_exited(&error), exited, "{error}");
    }
}

/// This is the race a scan can lose: the process exits between open and read.
#[cfg(target_os = "linux")]
#[test]
fn reading_an_exited_process_through_an_open_handle_counts_as_exited() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let mut stat = std::fs::File::open(format!("/proc/{}/stat", child.id())).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let error = std::io::Read::read_to_string(&mut stat, &mut String::new()).unwrap_err();

    assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    assert!(super::process_exited(&error));
}
