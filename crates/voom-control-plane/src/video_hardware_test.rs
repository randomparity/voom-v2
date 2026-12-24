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
