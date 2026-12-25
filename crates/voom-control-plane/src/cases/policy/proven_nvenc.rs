//! What the planner needs to choose between the GPU and the processor for a goal (ADR 0177).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use voom_core::{FileVersionId, QualityMetric, VoomError};
use voom_plan::ProvenNvenc;
use voom_policy::CompiledPolicy;
use voom_worker_protocol::{NvidiaVideoHardwareRequirement, VideoHardwareRequirement};

use crate::ControlPlane;
use crate::video_hardware::NodeVideoWorkers;

use super::tool_preflight::{PolicyToolTarget, TargetOwner, is_gpu_first};

impl ControlPlane {
    /// The jobs that a GPU of each file's node can do; empty when the policy names its encoders.
    pub(crate) async fn proven_nvenc_for_planning(
        &self,
        policy: &CompiledPolicy,
        versions: &[FileVersionId],
    ) -> Result<Vec<ProvenNvenc>, VoomError> {
        if !is_gpu_first(policy)? {
            return Ok(Vec::new());
        }
        let targets = (0..)
            .zip(versions)
            .map(|(ordinal, version)| PolicyToolTarget {
                ordinal,
                file_version_id: *version,
            })
            .collect::<Vec<_>>();
        let owners = self.resolve_target_owners(&targets).await?;
        let mut by_node = BTreeMap::new();
        let mut proven = Vec::new();
        for (version, owner) in versions.iter().zip(owners) {
            // A file without an owner cannot run at all, and planning already says so.
            let TargetOwner::Owned(node) = owner else {
                continue;
            };
            let jobs = match by_node.entry(node) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => new.insert(nvenc_jobs(&self.node_video_workers(node).await?)),
            };
            proven.extend(jobs.iter().map(|(metric, ten_bit)| ProvenNvenc {
                file_version_id: *version,
                metric: *metric,
                ten_bit: *ten_bit,
            }));
        }
        Ok(proven)
    }
}

/// Each metric and bit depth that these workers have proven for `hevc_nvenc`.
fn nvenc_jobs(workers: &NodeVideoWorkers) -> Vec<(QualityMetric, bool)> {
    QualityMetric::ALL
        .into_iter()
        .flat_map(|metric| [(metric, false), (metric, true)])
        .filter(|(metric, ten_bit)| {
            let requirement = VideoHardwareRequirement::Nvidia(NvidiaVideoHardwareRequirement {
                encoder: "hevc_nvenc".to_owned(),
                decoder: None,
                encode_pixel_format: ten_bit.then(|| "yuv420p10le".to_owned()),
            });
            workers.have_proven(&requirement, *metric)
        })
        .collect()
}
