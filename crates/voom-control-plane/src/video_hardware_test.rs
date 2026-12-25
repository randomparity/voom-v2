use time::OffsetDateTime;
use voom_core::{NodeIncarnationId, WorkerId, WorkerKind};

use super::*;

#[test]
fn only_the_last_start_that_reported_its_metrics_counts() {
    use MetricProof::{Missing, Proven, Unknown};
    use WorkerStatus::{Active, Registered, Retired};
    let starts = [(); 3].map(|()| NodeIncarnationId::generate().unwrap());
    for (name, workers, expected) in [
        ("offline", vec![(0, Retired, Proven)], true),
        (
            "tool replaced",
            vec![(0, Retired, Proven), (1, Active, Missing)],
            false,
        ),
        (
            "tool replaced, then offline",
            vec![(0, Retired, Proven), (1, Retired, Missing)],
            false,
        ),
        (
            "still starting after it was replaced",
            vec![(0, Retired, Missing), (1, Registered, Unknown)],
            true,
        ),
        (
            "a start that failed says nothing",
            vec![(0, Retired, Proven), (1, Retired, Unknown)],
            true,
        ),
        (
            "one of two workers",
            vec![(2, Active, Proven), (2, Active, Missing)],
            true,
        ),
        ("never ready", vec![(0, Retired, Unknown)], false),
    ] {
        let workers = (1..)
            .zip(workers)
            .map(|(id, (start, status, proof))| (worker(id, starts[start], status), proof))
            .collect::<Vec<_>>();
        let reports = workers
            .iter()
            .map(|(worker, proof)| (worker, *proof))
            .collect::<Vec<_>>();
        assert_eq!(can_measure(&reports), expected, "{name}");
    }
}

/// A goal uses the GPU only while the node still declares it.
#[test]
fn only_a_gpu_of_the_last_start_counts_as_proven() {
    use WorkerStatus::{Active, Registered, Retired};
    let starts = [(); 2].map(|()| NodeIncarnationId::generate().unwrap());
    let vmaf = Some(&["vmaf"][..]);
    let gpu = true;
    for (name, workers, expected) in [
        ("ready", vec![(0, Active, gpu, vmaf)], true),
        ("offline", vec![(0, Retired, gpu, vmaf)], true),
        ("no GPU", vec![(0, Active, false, vmaf)], false),
        (
            "other metric",
            vec![(0, Active, gpu, Some(&["xpsnr"][..]))],
            false,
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
    }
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
