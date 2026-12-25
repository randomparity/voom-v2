use time::OffsetDateTime;
use voom_core::{NodeIncarnationId, WorkerId, WorkerKind};

use super::*;

/// Devices and tools that the node no longer has do not count.
#[test]
fn only_the_last_start_that_reported_its_metrics_counts() {
    use WorkerStatus::{Active, Registered, Retired};
    let starts = [(); 2].map(|()| NodeIncarnationId::generate().unwrap());
    let vmaf = Some(&["vmaf"][..]);
    let xpsnr = Some(&["xpsnr"][..]);
    let gpu = true;
    for (name, workers, expected) in [
        ("ready", vec![(0, Active, gpu, vmaf)], true),
        ("offline", vec![(0, Retired, gpu, vmaf)], true),
        ("no GPU", vec![(0, Active, false, vmaf)], false),
        ("other metric", vec![(0, Active, gpu, xpsnr)], false),
        (
            "one of two workers",
            vec![(0, Active, gpu, vmaf), (0, Active, gpu, xpsnr)],
            true,
        ),
        (
            "tool replaced",
            vec![(0, Retired, gpu, vmaf), (1, Active, gpu, xpsnr)],
            false,
        ),
        (
            "tool replaced, then offline",
            vec![(0, Retired, gpu, vmaf), (1, Retired, gpu, xpsnr)],
            false,
        ),
        (
            "still starting after it was replaced",
            vec![(0, Retired, gpu, xpsnr), (1, Registered, gpu, None)],
            true,
        ),
        (
            "a start that failed says nothing",
            vec![(0, Retired, gpu, vmaf), (1, Retired, gpu, None)],
            true,
        ),
        ("first start", vec![(0, Registered, gpu, None)], true),
        ("never ready", vec![(0, Retired, gpu, None)], false),
        (
            "GPU removed",
            vec![(0, Retired, gpu, vmaf), (1, Active, false, vmaf)],
            false,
        ),
        (
            "restarting",
            vec![(0, Retired, gpu, vmaf), (1, Registered, gpu, None)],
            true,
        ),
        (
            "the other worker is ready first",
            vec![
                (0, Retired, gpu, vmaf),
                (1, Active, false, vmaf),
                (1, Registered, gpu, None),
            ],
            true,
        ),
        (
            "GPU added",
            vec![(0, Retired, false, vmaf), (1, Active, gpu, vmaf)],
            true,
        ),
    ] {
        let mut node = NodeVideoWorkers {
            workers: HashMap::new(),
            capabilities: Vec::new(),
        };
        for (id, (start, status, has_gpu, metrics)) in (1..).zip(workers) {
            let worker = worker(id, starts[start], status);
            node.capabilities
                .push(capability(worker.id, has_gpu, metrics));
            node.workers.insert(worker.id, worker);
        }
        let requirement = VideoHardwareRequirement::Nvidia(NvidiaVideoHardwareRequirement {
            encoder: "hevc_nvenc".to_owned(),
            decoder: None,
            encode_pixel_format: None,
        });
        let found = node.have_proven(&requirement, QualityMetric::Vmaf);
        assert_eq!(found, expected, "{name}");
        let lack = node.lack(&requirement, Some(QualityMetric::Vmaf));
        assert_eq!(lack.is_none(), expected, "{name}: {lack:?}");
    }
}

/// A file that only the processor can convert must fail, not wait, once that worker is gone.
#[test]
fn a_software_worker_that_was_removed_does_not_hold_a_file() {
    let starts = [(); 2].map(|()| NodeIncarnationId::generate().unwrap());
    let vmaf = Some(&["vmaf"][..]);
    let mut node = NodeVideoWorkers {
        workers: HashMap::new(),
        capabilities: Vec::new(),
    };
    for (id, start, status, has_gpu) in [
        (1, 0, WorkerStatus::Retired, false),
        (2, 1, WorkerStatus::Active, true),
    ] {
        let worker = worker(id, starts[start], status);
        node.capabilities.push(capability(worker.id, has_gpu, vmaf));
        node.workers.insert(worker.id, worker);
    }
    let software = VideoHardwareRequirement::software();

    let lack = node.lack(&software, Some(QualityMetric::Vmaf)).unwrap();
    assert!(lack.contains("vmaf"), "{lack}");
    assert!(node.lack(&software, None).is_none(), "ADR 0159: it waits");
}

fn capability(
    worker_id: WorkerId,
    has_gpu: bool,
    metrics: Option<&[&str]>,
) -> WorkerOperationCapability {
    let mut extra = serde_json::json!({});
    if let Some(metrics) = metrics {
        extra["quality_metrics"] = serde_json::json!(metrics);
    }
    let mut hardware = Vec::new();
    if has_gpu {
        hardware.push("nvidia:GPU-a".to_owned());
        extra["accelerator"] = serde_json::json!({
            "backend": "nvidia",
            "hardware_token": "nvidia:GPU-a",
            "device_uuid": "GPU-a",
            "device_name": "Test GPU",
            "driver_version": "595.80",
            "encoders": ["hevc_nvenc"],
            "decoders": [],
            "max_sessions": 2,
        });
    }
    WorkerOperationCapability {
        worker_id,
        hardware,
        extra,
    }
}

fn worker(id: u64, start: NodeIncarnationId, status: WorkerStatus) -> Worker {
    Worker {
        id: WorkerId(id),
        node_id: None,
        node_incarnation_id: Some(start),
        name: format!("worker-{id}"),
        kind: WorkerKind::Remote,
        status,
        registered_at: OffsetDateTime::UNIX_EPOCH,
        last_seen_at: OffsetDateTime::UNIX_EPOCH,
        retired_at: None,
        epoch: 1,
    }
}
