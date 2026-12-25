//! Matching video work to the device a worker declares.

use std::collections::{HashMap, HashSet};

use voom_core::quality_target::QualityMetric;
use voom_core::{NodeId, OperationKind, TicketOperation, VideoEncoderBackend, VoomError, WorkerId};
use voom_store::repo::execution::workers::{
    Worker, WorkerOperationCandidate, WorkerOperationCapability, WorkerStatus,
};
use voom_worker_protocol::{
    NvidiaVideoAcceleratorDescriptor, NvidiaVideoHardwareRequirement, TranscodeVideoProfile,
    VaapiVideoAcceleratorDescriptor, VaapiVideoHardwareRequirement, VideoAcceleratorDescriptor,
    VideoHardwareAssignment, VideoHardwareRequirement, VideoToolboxDecodeRequirement,
    VideoToolboxVideoAcceleratorDescriptor, VideoToolboxVideoHardwareRequirement,
    vaapi_hardware_token,
};

use crate::ControlPlane;

pub(crate) fn candidate_accelerator_descriptor(
    candidate: &WorkerOperationCandidate,
) -> Result<Option<VideoAcceleratorDescriptor>, VoomError> {
    let mut descriptors = Vec::new();
    for extra in &candidate.capability_extra {
        let Some(value) = extra.get("accelerator") else {
            continue;
        };
        descriptors.push(parse_descriptor(
            value,
            &format!("worker {}", candidate.worker_id.0),
        )?);
    }
    match descriptors.len() {
        0 => Ok(None),
        1 => Ok(descriptors.pop()),
        count => Err(VoomError::Config(format!(
            "worker {} advertises {count} accelerator descriptors for one operation",
            candidate.worker_id.0
        ))),
    }
}

pub(crate) fn historical_accelerator_descriptor(
    capability: &WorkerOperationCapability,
) -> Result<Option<VideoAcceleratorDescriptor>, VoomError> {
    let Some(value) = capability.extra.get("accelerator") else {
        return Ok(None);
    };
    parse_descriptor(value, "historical worker capability").map(Some)
}

/// What the history of a worker says about one quality metric (ADR 0176).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetricProof {
    Proven,
    Missing,
    /// The worker has never been ready, so nothing is known yet.
    Unknown,
}

/// The metric a transcode with a quality target is measured with.
pub(crate) fn wanted_quality_metric(payload: &serde_json::Value) -> Option<QualityMetric> {
    payload
        .get("resolved_profile")
        .or_else(|| payload.get("profile"))?
        .pointer("/quality_target/metric")
        .and_then(serde_json::Value::as_str)
        .and_then(|metric| QualityMetric::parse(metric).ok())
}

/// Whether a worker with these capability facts can measure `metric`.
pub(crate) fn metric_proof(
    capability_extra: &[serde_json::Value],
    metric: QualityMetric,
) -> MetricProof {
    let mut reported = capability_extra
        .iter()
        .filter_map(|extra| extra.get("quality_metrics")?.as_array())
        .peekable();
    if reported.peek().is_none() {
        MetricProof::Unknown
    } else if reported
        .flatten()
        .any(|name| name.as_str() == Some(metric.as_str()))
    {
        MetricProof::Proven
    } else {
        MetricProof::Missing
    }
}

/// Whether one of these workers of a node can measure a metric, or may still report that it can.
///
/// The tools of a node can change between two starts of its agent, so only the last start whose
/// workers reported their metrics counts. The metrics of a worker are known once it was ready.
fn can_measure(workers: &[(&Worker, MetricProof)]) -> bool {
    let last_report = workers
        .iter()
        .filter(|(_, proof)| *proof != MetricProof::Unknown)
        .max_by_key(|(worker, _)| worker.id)
        .map(|(worker, _)| &worker.node_incarnation_id);
    workers.iter().any(|(worker, proof)| match proof {
        MetricProof::Proven => last_report == Some(&worker.node_incarnation_id),
        MetricProof::Missing => false,
        MetricProof::Unknown => worker.status != WorkerStatus::Retired,
    })
}

/// The workers a node has ever declared for video, with what each one stated and proved.
pub(crate) struct NodeVideoWorkers {
    workers: HashMap<WorkerId, Worker>,
    capabilities: Vec<WorkerOperationCapability>,
}

impl ControlPlane {
    pub(crate) async fn node_video_workers(
        &self,
        node: NodeId,
    ) -> Result<NodeVideoWorkers, VoomError> {
        let workers = self
            .workers()
            .list_by_node(node)
            .await?
            .into_iter()
            .map(|worker| (worker.id, worker))
            .collect::<HashMap<_, _>>();
        let mut capabilities = self
            .workers()
            .operation_capability_history(&TicketOperation::from(OperationKind::TranscodeVideo))
            .await?;
        capabilities.retain(|capability| workers.contains_key(&capability.worker_id));
        Ok(NodeVideoWorkers {
            workers,
            capabilities,
        })
    }
}

impl NodeVideoWorkers {
    /// The workers whose device suits the requirement, with their proof of the metric.
    fn suitable(
        &self,
        requirement: &VideoHardwareRequirement,
        metric: Option<QualityMetric>,
    ) -> Vec<(&Worker, Option<MetricProof>)> {
        self.capabilities
            .iter()
            .filter_map(|capability| {
                let worker = self.workers.get(&capability.worker_id)?;
                let candidate = WorkerOperationCandidate {
                    worker_id: capability.worker_id,
                    active_leases: 0,
                    max_parallel: 0,
                    hardware: capability.hardware.clone(),
                    capability_extra: vec![capability.extra.clone()],
                };
                let suits = compatible_assignment(&candidate, Some(requirement), &HashSet::new())
                    != CandidateCompatibility::Incompatible;
                let proof = metric.map(|metric| metric_proof(&candidate.capability_extra, metric));
                suits.then_some((worker, proof))
            })
            .collect()
    }

    /// What none of these workers can do, or `None` when one could run the transcode.
    pub(crate) fn lack(
        &self,
        requirement: &VideoHardwareRequirement,
        metric: Option<QualityMetric>,
    ) -> Option<String> {
        let suitable = self.suitable(requirement, metric);
        if suitable.is_empty() {
            return Some("run this transcode".to_owned());
        }
        let metric = metric?;
        let reports = suitable
            .into_iter()
            .filter_map(|(worker, proof)| Some((worker, proof?)))
            .collect::<Vec<_>>();
        (!can_measure(&reports)).then(|| {
            format!(
                "run this transcode and measure its quality target with {}",
                metric.as_str()
            )
        })
    }

    /// Whether a device suits the requirement and can measure the metric, or may still report that
    /// it can. A device that the node no longer declares does not count: once any worker of a later
    /// start of the agent was ready, only the workers of that start do.
    pub(crate) fn have_proven(
        &self,
        requirement: &VideoHardwareRequirement,
        metric: QualityMetric,
    ) -> bool {
        let last_start = self
            .capabilities
            .iter()
            .filter(|capability| capability.extra.get("quality_metrics").is_some())
            .max_by_key(|capability| capability.worker_id)
            .and_then(|capability| self.workers.get(&capability.worker_id))
            .map(|worker| &worker.node_incarnation_id);
        self.suitable(requirement, Some(metric))
            .into_iter()
            .any(|(worker, proof)| match proof {
                Some(MetricProof::Proven) => last_start == Some(&worker.node_incarnation_id),
                Some(MetricProof::Unknown) => worker.status != WorkerStatus::Retired,
                Some(MetricProof::Missing) | None => false,
            })
    }
}

/// Every stored descriptor is `backend`-tagged: migration 0031 backfilled `nvidia`
/// onto the pre-#411 rows, so there is no untagged shape left to sniff for.
///
/// A backend this build does not know is a malformed-descriptor error for that one
/// worker; returning `Ok(None)` instead would let a device-bound worker pass as
/// unaccelerated and pick up software work (ADR 0049 §5).
fn parse_descriptor(
    value: &serde_json::Value,
    context: &str,
) -> Result<VideoAcceleratorDescriptor, VoomError> {
    serde_json::from_value(value.clone()).map_err(|error| {
        VoomError::Config(format!(
            "{context} has a malformed video accelerator descriptor: {error}"
        ))
    })
}

/// The requirement of an owner-node transcode: one whose payload carries the ADR 0075
/// `media_dispatch` envelope.
///
/// `None` for any other ticket, and when the requirement cannot be derived: that ticket
/// goes to a worker without an assignment, and the worker reports the failure (ADR 0159).
pub(crate) fn owner_node_requirement(
    kind: &TicketOperation,
    payload: &serde_json::Value,
) -> Option<VideoHardwareRequirement> {
    let operation = OperationKind::TranscodeVideo;
    let rendered = payload.get("rendered_payload")?;
    rendered.get("media_dispatch")?;
    if kind.normalize().matching_token() != TicketOperation::from(operation) {
        return None;
    }
    video_hardware_requirement(operation, rendered)
        .inspect_err(|error| {
            tracing::warn!(%error, "owner-node transcode has no derivable hardware requirement");
        })
        .ok()
        .flatten()
}

/// Write the assignment into an owner-node transcode's dispatch envelope.
pub(crate) fn assign_owner_node_hardware(
    payload: &mut serde_json::Value,
    assignment: &VideoHardwareAssignment,
) -> Result<(), VoomError> {
    let envelope = payload
        .pointer_mut("/rendered_payload/media_dispatch")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| {
            VoomError::Internal("owner-node transcode lost its media_dispatch envelope".to_owned())
        })?;
    let assignment = serde_json::to_value(assignment)
        .map_err(|error| VoomError::Internal(format!("serialize hardware assignment: {error}")))?;
    envelope.insert("hardware_assignment".to_owned(), assignment);
    Ok(())
}

/// The assignment naming the device a worker declares, whatever work it is for.
pub(crate) fn device_assignment(
    descriptor: &VideoAcceleratorDescriptor,
) -> VideoHardwareAssignment {
    let token = descriptor.hardware_token();
    match descriptor {
        VideoAcceleratorDescriptor::Nvidia(device) => {
            VideoHardwareAssignment::nvidia(token, device.device_uuid.clone())
        }
        VideoAcceleratorDescriptor::Vaapi(device) => {
            VideoHardwareAssignment::vaapi(token, device.pci_address.clone())
        }
        VideoAcceleratorDescriptor::VideoToolbox(device) => {
            VideoHardwareAssignment::video_toolbox(token, device.resource_id.clone())
        }
    }
}

pub(crate) fn video_hardware_requirement(
    operation: OperationKind,
    payload: &serde_json::Value,
) -> Result<Option<VideoHardwareRequirement>, VoomError> {
    if operation != OperationKind::TranscodeVideo {
        return Ok(None);
    }
    let profile_value = payload
        .get("resolved_profile")
        .or_else(|| payload.get("profile"))
        .ok_or_else(|| VoomError::Config("transcode payload missing profile".to_owned()))?;
    let profile: TranscodeVideoProfile = serde_json::from_value(profile_value.clone())
        .map_err(|error| VoomError::Config(format!("transcode profile malformed: {error}")))?;
    let descriptor = voom_core::encoder_descriptor(&profile.encoder).ok_or_else(|| {
        VoomError::Config(format!(
            "transcode profile names unknown encoder `{}`",
            profile.encoder
        ))
    })?;
    match descriptor.backend {
        VideoEncoderBackend::Software => Ok(Some(VideoHardwareRequirement::software())),
        VideoEncoderBackend::Nvidia => Ok(Some(VideoHardwareRequirement::Nvidia(
            NvidiaVideoHardwareRequirement {
                encoder: profile.encoder.clone(),
                decoder: nvidia_decode_requirement(&profile, payload)?,
                encode_pixel_format: ten_bit_encode_format(profile.pixel_format.as_deref()),
            },
        ))),
        VideoEncoderBackend::Vaapi => Ok(Some(VideoHardwareRequirement::Vaapi(
            VaapiVideoHardwareRequirement {
                encoder: profile.encoder.clone(),
                decoder: vaapi_decode_requirement(&profile, payload)?,
                encode_pixel_format: ten_bit_encode_format(profile.pixel_format.as_deref()),
            },
        ))),
        VideoEncoderBackend::VideoToolbox => Ok(Some(VideoHardwareRequirement::video_toolbox(
            &profile.encoder,
            videotoolbox_decode_requirement(&profile, payload)?,
        ))),
    }
}

fn nvidia_decode_requirement(
    profile: &TranscodeVideoProfile,
    payload: &serde_json::Value,
) -> Result<Option<String>, VoomError> {
    if !profile.decode.is_nvidia() {
        return Ok(None);
    }
    let codec = source_video_codec(payload).ok_or_else(|| {
        VoomError::Config("NVIDIA decode requires a known source video codec".to_owned())
    })?;
    let decoder = voom_core::nvidia_decoder_for_video_codec(codec).ok_or_else(|| {
        VoomError::Config(format!(
            "NVIDIA decode does not support source video codec `{codec}`"
        ))
    })?;
    Ok(Some(decoder.to_owned()))
}

/// Only a ten-bit format needs proof beyond the 8-bit baseline every device has. Planning always
/// names the format in the job (ADR 0165).
pub(crate) fn ten_bit_encode_format(pixel_format: Option<&str>) -> Option<String> {
    let format = pixel_format?;
    (voom_core::video_pixel_format_depth(format) == Some(10)).then(|| format.to_owned())
}

/// A VAAPI decode requirement names the canonical *source codec*, not a decoder:
/// `-hwaccel vaapi` uses the codec's own decoder, so the descriptor's `decoders`
/// list holds codecs and the requirement must be spelled the same way to match.
fn vaapi_decode_requirement(
    profile: &TranscodeVideoProfile,
    payload: &serde_json::Value,
) -> Result<Option<String>, VoomError> {
    if !profile.decode.is_vaapi() {
        return Ok(None);
    }
    let codec = source_video_codec(payload).ok_or_else(|| {
        VoomError::Config("VAAPI decode requires a known source video codec".to_owned())
    })?;
    let decode_codec = voom_core::vaapi_video_decode_codec(codec).ok_or_else(|| {
        VoomError::Config(format!(
            "VAAPI decode does not support source video codec `{codec}`"
        ))
    })?;
    Ok(Some(decode_codec.to_owned()))
}

/// A `VideoToolbox` decode requirement carries the source codec *and* its pixel
/// format: the platform advertises decode capability per (codec, pixel format) pair,
/// so naming the codec alone would match a device that cannot take these frames.
fn videotoolbox_decode_requirement(
    profile: &TranscodeVideoProfile,
    payload: &serde_json::Value,
) -> Result<Option<VideoToolboxDecodeRequirement>, VoomError> {
    if !profile.decode.is_video_toolbox() {
        return Ok(None);
    }
    let codec = source_video_codec(payload).ok_or_else(|| {
        VoomError::Config("VideoToolbox decode requires a known source video codec".to_owned())
    })?;
    let pixel_format = source_video_pixel_format(payload).ok_or_else(|| {
        VoomError::Config(
            "VideoToolbox decode requires a known source video pixel format".to_owned(),
        )
    })?;
    Ok(Some(VideoToolboxDecodeRequirement {
        codec: codec.to_owned(),
        pixel_format: pixel_format.to_owned(),
    }))
}

/// A device-bound requirement can only be satisfied by a worker with a live
/// endpoint, because dispatch re-verifies the device's identity before acquiring the
/// lease. Written as an exhaustive match so a fifth backend cannot default to the
/// software path and skip that verification.
pub(crate) const fn requires_accelerator(requirement: Option<&VideoHardwareRequirement>) -> bool {
    match requirement {
        Some(
            VideoHardwareRequirement::Nvidia(_)
            | VideoHardwareRequirement::Vaapi(_)
            | VideoHardwareRequirement::VideoToolbox(_),
        ) => true,
        Some(VideoHardwareRequirement::Software(_)) | None => false,
    }
}

fn source_video_pixel_format(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get("source_video_pixel_format")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            payload
                .get("input")
                .and_then(|input| input.get("video_pixel_format"))
                .and_then(serde_json::Value::as_str)
        })
}

fn source_video_codec(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get("source_video_codec")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            payload
                .get("input")
                .and_then(|input| input.get("video_codec"))
                .and_then(serde_json::Value::as_str)
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CandidateCompatibility {
    Incompatible,
    Compatible(Option<VideoHardwareAssignment>),
}

/// Pairs a profile-derived requirement with the device a candidate advertises.
///
/// The match is exhaustive over both the requirement and the descriptor
/// vocabularies with no wildcard arm, so a fifth backend on either side fails to
/// compile rather than inheriting whichever default happened to sit last. A
/// requirement and a descriptor naming different backends are incompatible, never
/// an error: ADR 0049 §6 forbids one worker's hardware from breaking projection for
/// the rest of the fleet.
pub(crate) fn compatible_assignment(
    candidate: &WorkerOperationCandidate,
    requirement: Option<&VideoHardwareRequirement>,
    conflicts: &HashSet<String>,
) -> CandidateCompatibility {
    let Some(requirement) = requirement else {
        return CandidateCompatibility::Compatible(None);
    };
    // A descriptor this build cannot read excludes the candidate outright. It must
    // not become an error — that is what ADR 0049 §6 forbids and what the comment
    // above promises — and it must not read as "no accelerator" either, which is
    // why this returns `Incompatible` rather than falling through with `None`: a
    // device-bound worker passing as unaccelerated is the ADR 0049 §5 hazard.
    let descriptor = match candidate_accelerator_descriptor(candidate) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            tracing::warn!(
                worker_id = candidate.worker_id.0,
                %error,
                "excluding candidate with an unreadable accelerator descriptor"
            );
            return CandidateCompatibility::Incompatible;
        }
    };
    let matches = match (requirement, &descriptor) {
        (VideoHardwareRequirement::Software(_), None) if candidate.hardware.is_empty() => {
            return CandidateCompatibility::Compatible(None);
        }
        (VideoHardwareRequirement::Software(_), None | Some(_))
        | (
            VideoHardwareRequirement::Nvidia(_)
            | VideoHardwareRequirement::Vaapi(_)
            | VideoHardwareRequirement::VideoToolbox(_),
            None,
        )
        | (
            VideoHardwareRequirement::Nvidia(_),
            Some(
                VideoAcceleratorDescriptor::Vaapi(_) | VideoAcceleratorDescriptor::VideoToolbox(_),
            ),
        )
        | (
            VideoHardwareRequirement::Vaapi(_),
            Some(
                VideoAcceleratorDescriptor::Nvidia(_) | VideoAcceleratorDescriptor::VideoToolbox(_),
            ),
        )
        | (
            VideoHardwareRequirement::VideoToolbox(_),
            Some(VideoAcceleratorDescriptor::Nvidia(_) | VideoAcceleratorDescriptor::Vaapi(_)),
        ) => false,
        (
            VideoHardwareRequirement::Nvidia(required),
            Some(VideoAcceleratorDescriptor::Nvidia(device)),
        ) => nvidia_matches(candidate, conflicts, required, device),
        (
            VideoHardwareRequirement::Vaapi(required),
            Some(VideoAcceleratorDescriptor::Vaapi(device)),
        ) => vaapi_matches(candidate, conflicts, required, device),
        (
            VideoHardwareRequirement::VideoToolbox(required),
            Some(VideoAcceleratorDescriptor::VideoToolbox(device)),
        ) => videotoolbox_matches(candidate, conflicts, required, device),
    };
    match descriptor {
        Some(device) if matches => {
            CandidateCompatibility::Compatible(Some(device_assignment(&device)))
        }
        _ => CandidateCompatibility::Incompatible,
    }
}

fn nvidia_matches(
    candidate: &WorkerOperationCandidate,
    conflicts: &HashSet<String>,
    required: &NvidiaVideoHardwareRequirement,
    device: &NvidiaVideoAcceleratorDescriptor,
) -> bool {
    !conflicts.contains(&device.hardware_token)
        && candidate.hardware.contains(&device.hardware_token)
        && device.encoders.contains(&required.encoder)
        && required
            .decoder
            .as_ref()
            .is_none_or(|decoder| device.decoders.contains(decoder))
        && nvidia_encode_format_proven(required, device)
}

/// The NVIDIA counterpart of [`vaapi_encode_format_proven`] (ADR 0165).
pub(crate) fn nvidia_encode_format_proven(
    required: &NvidiaVideoHardwareRequirement,
    device: &NvidiaVideoAcceleratorDescriptor,
) -> bool {
    required
        .encode_pixel_format
        .as_ref()
        .is_none_or(|format| device.encode_pixel_formats.contains(format))
}

/// A requirement naming an encode surface format matches only a device whose startup
/// probe proved it (ADR 0158); no named format is the 8-bit baseline every device proves.
pub(crate) fn vaapi_encode_format_proven(
    required: &VaapiVideoHardwareRequirement,
    device: &VaapiVideoAcceleratorDescriptor,
) -> bool {
    required
        .encode_pixel_format
        .as_ref()
        .is_none_or(|format| device.encode_pixel_formats.contains(format))
}

/// A VAAPI requirement matches only a live, identity-verified VAAPI descriptor on
/// the same device: the token derived from the descriptor's PCI address must be one
/// the candidate still advertises in `hardware`, so the assignment names the device
/// the worker actually bound (ADR 0052 §1). A VAAPI-decode requirement additionally
/// needs the source codec to have decoded on that device at startup — the
/// descriptor lists codecs, not decoder names, because `-hwaccel vaapi` has none.
fn vaapi_matches(
    candidate: &WorkerOperationCandidate,
    conflicts: &HashSet<String>,
    required: &VaapiVideoHardwareRequirement,
    device: &VaapiVideoAcceleratorDescriptor,
) -> bool {
    let token = vaapi_hardware_token(&device.pci_address);
    !conflicts.contains(&token)
        && candidate.hardware.contains(&token)
        && device.encoders.contains(&required.encoder)
        && vaapi_encode_format_proven(required, device)
        && required
            .decoder
            .as_ref()
            .is_none_or(|codec| device.decoders.contains(codec))
}

/// A `VideoToolbox` requirement matches only a host-bound `VideoToolbox` descriptor
/// whose advertised decode capability covers the exact (codec, pixel format) pair the
/// source needs — the platform advertises decode per pair, not per codec.
fn videotoolbox_matches(
    candidate: &WorkerOperationCandidate,
    conflicts: &HashSet<String>,
    required: &VideoToolboxVideoHardwareRequirement,
    device: &VideoToolboxVideoAcceleratorDescriptor,
) -> bool {
    !conflicts.contains(&device.hardware_token)
        && candidate.hardware.contains(&device.hardware_token)
        && device.encoders.contains(&required.encoder)
        && required
            .decoder
            .as_ref()
            .is_none_or(|decoder| videotoolbox_decoder_matches(&device.decoders, decoder))
}

pub(crate) fn videotoolbox_decoder_matches(
    capabilities: &[voom_worker_protocol::VideoToolboxDecodeCapability],
    required: &VideoToolboxDecodeRequirement,
) -> bool {
    capabilities.iter().any(|capability| {
        capability.codec == required.codec
            && capability.pixel_formats.contains(&required.pixel_format)
    })
}

#[cfg(test)]
#[path = "video_hardware_test.rs"]
mod tests;
