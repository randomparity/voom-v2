use std::collections::{BTreeMap, BTreeSet, HashMap};

use voom_core::{
    FileVersionId, NodeId, OperationKind, StorageRootId, TicketOperation, VideoDecodeMode,
    VideoEncoderBackend, VoomError, WorkerId,
};
use voom_policy::compiled::CompiledTranscodeVideoOperation;
use voom_policy::{CompiledOperation, CompiledPolicy, PolicyTool, VideoProfileRef};
use voom_store::repo::execution::artifact_access_resolution::{
    AccessResolutionError, ResolvedLocation, resolve_file_locations,
};
use voom_store::repo::execution::nodes::NodeStatus;
use voom_store::repo::execution::workers::{Worker, WorkerOperationCandidate};
use voom_store::repo::policy::scan_candidates::LiveRootedLocation;
use voom_worker_protocol::VideoAcceleratorDescriptor;

use crate::ControlPlane;
use crate::operation_source::single_live_rooted;
use crate::video_hardware::{candidate_accelerator_descriptor, ten_bit_encode_format};

const LEGACY_REQUIRES_TOOLS_WARNING: &str = "metadata_requires_tools_deferred";

/// One stored policy target whose storage owner must satisfy the tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PolicyToolTarget {
    pub(crate) ordinal: u32,
    pub(crate) file_version_id: FileVersionId,
}

pub(super) struct UnavailableTool {
    subject: String,
    reason: String,
    guidance: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EligibilityFinding {
    MissingCapability,
    MissingGrant,
    Denied,
    Effective,
}

/// Where one stored target's storage lives, or why it cannot dispatch.
pub(super) enum TargetOwner {
    Owned(NodeId),
    Unavailable(UnavailableTool),
}

struct OwnerWorkerSet {
    node_name: String,
    live_worker_ids: BTreeSet<WorkerId>,
    /// Why the owner node can vouch for no worker at all, when that is the
    /// case. Tool observation reports this once per required tool token, so a
    /// policy that requires no token but does require a video backend would
    /// otherwise drop it and blame the backend for an unready node.
    unready_reason: Option<String>,
}

/// Why the node itself cannot vouch for any worker right now.
fn node_readiness_problem(
    node: &voom_store::repo::execution::nodes::Node,
    now: time::OffsetDateTime,
) -> Option<String> {
    if node.status == NodeStatus::Stale || node.status == NodeStatus::Retired {
        return crate::cases::execution::remote_execution::validate_remote_node_freshness(
            node.status,
            node.last_seen_at,
            node.heartbeat_ttl_seconds,
            node.id,
            now,
            true,
        )
        .err()
        .map(|error| error.to_string());
    }
    if node.active_incarnation_id.is_none() {
        return Some("owner node has no active agent incarnation".to_owned());
    }
    crate::cases::execution::remote_execution::validate_remote_node_freshness(
        node.status,
        node.last_seen_at,
        node.heartbeat_ttl_seconds,
        node.id,
        now,
        true,
    )
    .err()
    .map(|error| error.to_string())
}

fn push_all_unavailable(
    unavailable: &mut Vec<UnavailableTool>,
    tools: &[PolicyTool],
    node_name: &str,
    reason: &str,
) {
    for tool in tools {
        unavailable.push(UnavailableTool {
            subject: format!("{} on node \"{node_name}\"", tool.as_str()),
            reason: reason.to_owned(),
            guidance: guidance(*tool),
        });
    }
}

impl ControlPlane {
    pub(crate) async fn preflight_policy_tools(
        &self,
        policy: &mut CompiledPolicy,
        targets: &[PolicyToolTarget],
    ) -> Result<(), VoomError> {
        let tools = normalize_policy_tool_requirements(policy)?;
        let video_requirements = policy_video_backend_requirements(policy)?;
        if tools.is_empty() && !video_requirements.any() {
            return Ok(());
        }

        let mut unavailable = Vec::new();
        let mut owners: BTreeSet<NodeId> = BTreeSet::new();
        for owner in self.resolve_target_owners(targets).await? {
            match owner {
                TargetOwner::Owned(node_id) => {
                    owners.insert(node_id);
                }
                TargetOwner::Unavailable(item) => unavailable.push(item),
            }
        }
        let mut owner_workers = BTreeMap::new();
        for node_id in &owners {
            let workers = self
                .observe_node_tools(*node_id, &tools, &mut unavailable)
                .await?;
            owner_workers.insert(*node_id, workers);
        }
        if !unavailable.is_empty() {
            return Err(VoomError::PolicyExecution(format_unavailable_tools(
                &policy.slug,
                &unavailable,
            )));
        }
        self.preflight_video_hardware(&policy.slug, &video_requirements, &owner_workers)
            .await
    }

    /// Resolve every stored target to the node that owns its storage, in
    /// target order, with a bounded number of queries.
    ///
    /// A target that can never dispatch — no live rooted location, or a root
    /// nobody owns — is an unavailable observation rather than a host guess
    /// (ADR 0076 §1). Database failures propagate and abort observation.
    pub(super) async fn resolve_target_owners(
        &self,
        targets: &[PolicyToolTarget],
    ) -> Result<Vec<TargetOwner>, VoomError> {
        let versions: Vec<FileVersionId> = targets.iter().map(|t| t.file_version_id).collect();
        let mut rooted: HashMap<FileVersionId, Vec<LiveRootedLocation>> = HashMap::new();
        for location in self
            .policy_inputs()
            .list_live_rooted_locations_for_versions(&versions)
            .await?
        {
            rooted
                .entry(location.file_version_id)
                .or_default()
                .push(location);
        }
        let located = targets
            .iter()
            .map(|target| {
                let locations = rooted
                    .get(&target.file_version_id)
                    .cloned()
                    .unwrap_or_default();
                match single_live_rooted(target.file_version_id, locations) {
                    Ok(location) => Ok(Ok((target, location))),
                    Err(error @ VoomError::Config(_)) => Ok(Err(UnavailableTool {
                        subject: format!("target {}", target.ordinal),
                        reason: error.to_string(),
                        guidance: "re-scan or re-ingest the file onto an owned storage root",
                    })),
                    Err(error) => Err(error),
                }
            })
            .collect::<Result<Vec<_>, VoomError>>()?;
        let requests: Vec<_> = located
            .iter()
            .flatten()
            .map(|(_, l)| (l.file_location_id, l.storage_root_id))
            .collect();
        let mut resolutions = resolve_file_locations(&self.pool, &requests)
            .await
            .map_err(|error| owner_resolution_database_error(&error))?
            .into_iter();
        let mut owners = Vec::with_capacity(located.len());
        for entry in located {
            owners.push(match entry {
                Ok((target, location)) => {
                    let resolved = resolutions.next().ok_or_else(missing_resolution)?;
                    owner_from_resolution(target, location.storage_root_id, resolved)?
                }
                Err(unavailable) => TargetOwner::Unavailable(unavailable),
            });
        }
        Ok(owners)
    }
}

fn missing_resolution() -> VoomError {
    VoomError::Internal("policy target owner resolution lost a located target".to_owned())
}

fn owner_resolution_database_error(error: &AccessResolutionError) -> VoomError {
    VoomError::database(format!("resolve policy target storage owner: {error}"))
}

fn owner_from_resolution(
    target: &PolicyToolTarget,
    storage_root_id: StorageRootId,
    resolved: Result<ResolvedLocation, AccessResolutionError>,
) -> Result<TargetOwner, VoomError> {
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(
            error @ (AccessResolutionError::InvalidRootState { .. }
            | AccessResolutionError::InvalidLocationState { .. }),
        ) => {
            return Ok(TargetOwner::Unavailable(UnavailableTool {
                subject: format!(
                    "target {} (storage root {})",
                    target.ordinal, storage_root_id.0
                ),
                reason: error.to_string(),
                guidance: "restore the storage root before executing",
            }));
        }
        Err(error) => return Err(owner_resolution_database_error(&error)),
    };
    let owner_node_id = u64::try_from(resolved.owner_node_id).map_err(|_| {
        VoomError::database(format!(
            "storage root {} owner node id was negative: {}",
            storage_root_id.0, resolved.owner_node_id
        ))
    })?;
    Ok(TargetOwner::Owned(NodeId(owner_node_id)))
}

impl ControlPlane {
    /// Observe every required tool against one owner node (ADR 0076 §2).
    ///
    /// Every unavailable finding is appended; database errors propagate and
    /// abort observation immediately with their specific context.
    async fn observe_node_tools(
        &self,
        node_id: NodeId,
        tools: &[PolicyTool],
        unavailable: &mut Vec<UnavailableTool>,
    ) -> Result<OwnerWorkerSet, VoomError> {
        let node = self.nodes().get(node_id).await?.ok_or_else(|| {
            VoomError::database(format!("owner node {node_id} disappeared during preflight"))
        })?;
        if let Some(reason) = node_readiness_problem(&node, self.clock().now()) {
            push_all_unavailable(unavailable, tools, &node.name, &reason);
            return Ok(OwnerWorkerSet {
                node_name: node.name,
                live_worker_ids: BTreeSet::new(),
                unready_reason: Some(reason),
            });
        }
        let Some(active_incarnation) = node.active_incarnation_id.as_ref() else {
            return Ok(OwnerWorkerSet {
                node_name: node.name,
                live_worker_ids: BTreeSet::new(),
                unready_reason: Some("owner node has no active agent incarnation".to_owned()),
            });
        };
        let workers = self.workers().list_by_node(node_id).await?;
        let bound: Vec<&Worker> = workers
            .iter()
            .filter(|worker| worker.node_incarnation_id.as_ref() == Some(active_incarnation))
            .collect();
        let live: Vec<&Worker> = bound
            .iter()
            .copied()
            .filter(|worker| is_live(worker))
            .collect();
        if bound.is_empty() || live.is_empty() {
            let reason = if workers.is_empty() {
                "no agent-supervised workers are registered".to_owned()
            } else if bound.is_empty() {
                format!(
                    "none of the node's {} registered worker(s) is bound to its \
                     active incarnation",
                    workers.len()
                )
            } else {
                "every worker bound to the active incarnation is declared but not ready, stale, or retired"
                    .to_owned()
            };
            push_all_unavailable(unavailable, tools, &node.name, &reason);
            return Ok(OwnerWorkerSet {
                node_name: node.name,
                live_worker_ids: BTreeSet::new(),
                unready_reason: Some(reason),
            });
        }
        for tool in tools {
            let mut findings = Vec::new();
            for worker in &live {
                findings.extend(
                    self.worker_eligibility_findings(worker, tool_operations(*tool))
                        .await?,
                );
            }
            if !findings.contains(&EligibilityFinding::Effective) {
                unavailable.push(UnavailableTool {
                    subject: format!("{} on node \"{}\"", tool.as_str(), node.name),
                    reason: unavailable_eligibility_reason(&findings),
                    guidance: guidance(*tool),
                });
            }
        }
        Ok(OwnerWorkerSet {
            node_name: node.name,
            live_worker_ids: live.iter().map(|worker| worker.id).collect(),
            unready_reason: None,
        })
    }

    async fn preflight_video_hardware(
        &self,
        policy_slug: &str,
        requirements: &VideoBackendRequirements,
        owner_workers: &BTreeMap<NodeId, OwnerWorkerSet>,
    ) -> Result<(), VoomError> {
        if !requirements.any() {
            return Ok(());
        }
        let candidates = self
            .workers()
            .operation_candidates(&TicketOperation::from(OperationKind::TranscodeVideo))
            .await?;
        let mut missing = Vec::new();
        for owner in owner_workers.values() {
            let availability =
                backend_availability(&candidates, &owner.live_worker_ids, requirements);
            let backends = missing_backend_workers(requirements, &availability, &owner.node_name);
            if backends.is_empty() {
                continue;
            }
            // Lead with the node's own reason when it has one: "run a node
            // agent with an ffmpeg worker" is unactionable advice for an
            // operator whose agent is already running but unbound or stale.
            if let Some(reason) = &owner.unready_reason {
                missing.push(format!(
                    "owner node \"{}\" can vouch for no worker: {reason}",
                    owner.node_name
                ));
            }
            missing.extend(backends);
        }
        if missing.is_empty() {
            return Ok(());
        }
        Err(VoomError::PolicyExecution(format!(
            "video hardware preflight failed for policy `{policy_slug}`:\n- {}",
            missing.join("\n- ")
        )))
    }

    async fn worker_eligibility_findings(
        &self,
        worker: &Worker,
        operations: &[OperationKind],
    ) -> Result<Vec<EligibilityFinding>, VoomError> {
        let mut findings = Vec::with_capacity(operations.len());
        for operation in operations {
            let operation = TicketOperation::from(*operation);
            let eligibility = self
                .workers()
                .operation_eligibility(worker.id, &operation)
                .await?;
            let finding = if !eligibility.has_capability {
                EligibilityFinding::MissingCapability
            } else if eligibility.is_denied {
                EligibilityFinding::Denied
            } else if !eligibility.has_grant {
                EligibilityFinding::MissingGrant
            } else {
                EligibilityFinding::Effective
            };
            findings.push(finding);
        }
        Ok(findings)
    }
}

/// NVIDIA and VAAPI track uncovered profiles because separate profiles may use different devices.
#[derive(Default)]
struct BackendAvailability {
    available: BTreeSet<VideoEncoderBackend>,
    missing_nvidia: BTreeSet<DeviceRequirement>,
    missing_vaapi: BTreeSet<DeviceRequirement>,
}

fn backend_availability(
    candidates: &[WorkerOperationCandidate],
    proven: &BTreeSet<WorkerId>,
    requirements: &VideoBackendRequirements,
) -> BackendAvailability {
    let mut availability = BackendAvailability {
        missing_nvidia: requirements.nvidia.clone(),
        missing_vaapi: requirements.vaapi.clone(),
        ..BackendAvailability::default()
    };
    for candidate in candidates {
        if !proven.contains(&candidate.worker_id) {
            continue;
        }
        // ADR 0049 §6: one unreadable descriptor contributes no availability,
        // but never turns the whole fleet observation into a repository error.
        let descriptor = match candidate_accelerator_descriptor(candidate) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                tracing::warn!(
                    worker_id = candidate.worker_id.0,
                    %error,
                    "skipping worker with an unreadable accelerator descriptor \
                     during video hardware preflight"
                );
                continue;
            }
        };
        match descriptor {
            Some(VideoAcceleratorDescriptor::Nvidia(device))
                if device
                    .encoders
                    .iter()
                    .any(|encoder| encoder == "hevc_nvenc") =>
            {
                availability.available.insert(VideoEncoderBackend::Nvidia);
                availability.missing_nvidia.retain(|required| {
                    !required.met_by(&device.decoders, &device.encode_pixel_formats)
                });
            }
            Some(VideoAcceleratorDescriptor::Vaapi(device))
                if device
                    .encoders
                    .iter()
                    .any(|encoder| encoder == "hevc_vaapi") =>
            {
                availability.missing_vaapi.retain(|required| {
                    !required.met_by(&device.decoders, &device.encode_pixel_formats)
                });
            }
            Some(VideoAcceleratorDescriptor::VideoToolbox(device)) => {
                let has_encoders = requirements
                    .videotoolbox_encoders
                    .iter()
                    .all(|required| device.encoders.iter().any(|item| item == required));
                let has_decoder =
                    !requirements.videotoolbox.hardware_decode || !device.decoders.is_empty();
                if has_encoders && has_decoder {
                    availability
                        .available
                        .insert(VideoEncoderBackend::VideoToolbox);
                }
            }
            None if candidate.hardware.is_empty() => {
                availability.available.insert(VideoEncoderBackend::Software);
            }
            Some(VideoAcceleratorDescriptor::Nvidia(_) | VideoAcceleratorDescriptor::Vaapi(_))
            | None => {}
        }
    }
    availability
}

/// One operator-actionable line per required backend that has no live worker.
fn missing_backend_workers(
    requirements: &VideoBackendRequirements,
    availability: &BackendAvailability,
    owner_node: &str,
) -> Vec<String> {
    let guidance =
        |worker: &str| format!("run a node agent with {worker} on owner node \"{owner_node}\"");
    let mut missing = Vec::new();
    if requirements.software
        && !availability
            .available
            .contains(&VideoEncoderBackend::Software)
    {
        missing.push(format!(
            "software transcode profiles require an unbound ffmpeg worker; {}",
            guidance("an unbound ffmpeg worker")
        ));
    }
    if requirements.gpu_first
        && ![VideoEncoderBackend::Software, VideoEncoderBackend::Nvidia]
            .iter()
            .any(|backend| availability.available.contains(backend))
    {
        missing.push(format!(
            "a goal requires an unbound or NVIDIA-bound ffmpeg worker; {}",
            guidance("one of them")
        ));
    }
    for required in &availability.missing_nvidia {
        let decoder = if required.hardware_decode {
            " with at least one advertised CUVID decoder"
        } else {
            ""
        };
        let format = required.encode_format_clause();
        missing.push(format!(
            "hevc_nvenc profiles require a live NVIDIA-bound ffmpeg worker{decoder}{format} on \
             owner node \"{owner_node}\"; configure the owner node's ffmpeg worker with its \
             probe-verified NVIDIA accelerator descriptor"
        ));
    }
    for required in &availability.missing_vaapi {
        let decoder = if required.hardware_decode {
            " with at least one probed VAAPI decoder"
        } else {
            ""
        };
        let format = required.encode_format_clause();
        missing.push(format!(
            "hevc_vaapi profiles require a live VAAPI-bound ffmpeg worker{decoder}{format} on owner \
             node \"{owner_node}\"; configure the owner node's ffmpeg worker with its \
             probe-verified VAAPI accelerator descriptor"
        ));
    }
    if requirements.videotoolbox.required
        && !availability
            .available
            .contains(&VideoEncoderBackend::VideoToolbox)
    {
        let encoders = requirements
            .videotoolbox_encoders
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let decoder = if requirements.videotoolbox.hardware_decode {
            " with at least one advertised VideoToolbox decoder"
        } else {
            ""
        };
        missing.push(format!(
            "VideoToolbox profiles require a live host-bound ffmpeg worker advertising \
             [{encoders}]{decoder} on owner node \"{owner_node}\"; configure the owner node's \
             ffmpeg worker with its probe-verified VideoToolbox accelerator descriptor"
        ));
    }
    missing
}

/// What one accelerator backend's profiles need from the fleet: whether any profile
/// targets it at all, and whether any of those also selects hardware decode, which
/// needs a device that probed a decoder as well as an encoder.
#[derive(Default)]
struct BackendRequirement {
    required: bool,
    hardware_decode: bool,
}

/// One profile must find its encode and decode proof on the same device.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DeviceRequirement {
    hardware_decode: bool,
    encode_pixel_format: Option<String>,
}

impl DeviceRequirement {
    /// Match spawn: only ten-bit formats need proof beyond the baseline. A profile that names no
    /// format gets one per file at planning, so it asks for nothing here.
    fn new(hardware_decode: bool, pixel_format: Option<&str>) -> Self {
        Self {
            hardware_decode,
            encode_pixel_format: ten_bit_encode_format(pixel_format),
        }
    }

    fn met_by(&self, decoders: &[String], encode_pixel_formats: &[String]) -> bool {
        (!self.hardware_decode || !decoders.is_empty())
            && self
                .encode_pixel_format
                .as_ref()
                .is_none_or(|format| encode_pixel_formats.contains(format))
    }

    fn encode_format_clause(&self) -> String {
        self.encode_pixel_format
            .as_ref()
            .map_or_else(String::new, |format| {
                format!(" with proven encode pixel format `{format}`")
            })
    }
}

/// Software has no decode variant to track: software decode is the omitted default
/// and needs nothing from a device.
#[derive(Default)]
struct VideoBackendRequirements {
    software: bool,
    /// Software or NVIDIA, as each file needs (ADR 0177).
    gpu_first: bool,
    nvidia: BTreeSet<DeviceRequirement>,
    vaapi: BTreeSet<DeviceRequirement>,
    videotoolbox: BackendRequirement,
    /// `VideoToolbox` is the one backend with more than one encoder, so preflight
    /// must check the device advertises the specific encoders the policy names
    /// rather than only that some `VideoToolbox` device is bound.
    videotoolbox_encoders: BTreeSet<String>,
}

impl VideoBackendRequirements {
    fn any(&self) -> bool {
        self.software
            || self.gpu_first
            || !self.nvidia.is_empty()
            || !self.vaapi.is_empty()
            || self.videotoolbox.required
    }
}

/// Whether a video step of the policy leaves the encoder open.
pub(super) fn is_gpu_first(policy: &CompiledPolicy) -> Result<bool, VoomError> {
    Ok(policy_video_backend_requirements(policy)?.gpu_first)
}

fn policy_video_backend_requirements(
    policy: &CompiledPolicy,
) -> Result<VideoBackendRequirements, VoomError> {
    let mut requirements = VideoBackendRequirements::default();
    for phase in &policy.phases {
        collect_video_backend_requirements(&phase.operations, &mut requirements)?;
    }
    Ok(requirements)
}

fn collect_video_backend_requirements(
    operations: &[CompiledOperation],
    requirements: &mut VideoBackendRequirements,
) -> Result<(), VoomError> {
    for operation in operations {
        match operation {
            CompiledOperation::TranscodeVideo(operation) => {
                record_transcode_video_requirement(operation, requirements)?;
            }
            CompiledOperation::Conditional(conditional) => {
                collect_video_backend_requirements(&conditional.operations, requirements)?;
            }
            CompiledOperation::Rules(rules) => {
                for rule in &rules.rules {
                    collect_video_backend_requirements(&rule.operations, requirements)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Which backend a profile needs is its encoder descriptor's `backend`, never a
/// string comparison against one encoder name. Classifying by name gives every
/// unrecognized hardware encoder a *software* requirement, so it would be
/// preflighted and dispatched against a CPU worker — the silent software fallback
/// issue #409 forbids. An encoder with no descriptor cannot be classified at all
/// and fails loud.
fn record_transcode_video_requirement(
    operation: &CompiledTranscodeVideoOperation,
    requirements: &mut VideoBackendRequirements,
) -> Result<(), VoomError> {
    if operation.is_gpu_first() {
        requirements.gpu_first = true;
        return Ok(());
    }
    let (encoder, decode, pixel_format) = transcode_video_settings(operation)?;
    let descriptor = voom_core::encoder_descriptor(encoder).ok_or_else(|| {
        VoomError::PolicyExecution(format!(
            "video hardware preflight cannot classify unknown encoder `{encoder}`"
        ))
    })?;
    match descriptor.backend {
        VideoEncoderBackend::Software => requirements.software = true,
        VideoEncoderBackend::Nvidia => {
            requirements
                .nvidia
                .insert(DeviceRequirement::new(decode.is_nvidia(), pixel_format));
        }
        VideoEncoderBackend::Vaapi => {
            requirements
                .vaapi
                .insert(DeviceRequirement::new(decode.is_vaapi(), pixel_format));
        }
        VideoEncoderBackend::VideoToolbox => {
            requirements.videotoolbox.required = true;
            requirements.videotoolbox.hardware_decode |= decode.is_video_toolbox();
            requirements
                .videotoolbox_encoders
                .insert(encoder.to_owned());
        }
    }
    Ok(())
}

fn transcode_video_settings(
    operation: &CompiledTranscodeVideoOperation,
) -> Result<(&str, &VideoDecodeMode, Option<&str>), VoomError> {
    if let Some(profile) = &operation.resolved_profile {
        return Ok((
            profile.encoder.as_str(),
            &profile.decode,
            profile.pixel_format.as_deref(),
        ));
    }
    match &operation.profile {
        VideoProfileRef::Inline(settings) => Ok((
            settings.encoder.as_str(),
            &settings.decode,
            settings.pixel_format.as_deref(),
        )),
        VideoProfileRef::Named(_) => Err(VoomError::PolicyExecution(
            "video hardware preflight requires resolved named profiles".to_owned(),
        )),
    }
}

fn unavailable_eligibility_reason(findings: &[EligibilityFinding]) -> String {
    if findings.contains(&EligibilityFinding::Denied) {
        return "the node's live workers matching this tool are denied and none is effective"
            .to_owned();
    }
    if findings.contains(&EligibilityFinding::MissingGrant) {
        return "the node's live workers have the capability but no execute grant".to_owned();
    }
    "the node's live workers do not advertise a matching capability".to_owned()
}

/// Type stored tool metadata and remove the superseded deferred warning in memory.
///
/// # Errors
/// Returns `PolicyExecution` when a stored requirement is malformed or unknown.
pub(crate) fn normalize_policy_tool_requirements(
    policy: &mut CompiledPolicy,
) -> Result<Vec<PolicyTool>, VoomError> {
    let tools = policy.required_tools().map_err(|error| {
        VoomError::PolicyExecution(format!(
            "policy `{}` has invalid tool requirements: {error}",
            policy.slug
        ))
    })?;
    policy
        .warnings
        .retain(|warning| warning.code != LEGACY_REQUIRES_TOOLS_WARNING);
    Ok(tools)
}

fn is_live(worker: &Worker) -> bool {
    worker.accepts_new_work()
}

fn format_unavailable_tools(policy_slug: &str, unavailable: &[UnavailableTool]) -> String {
    let mut message = format!("tool requirement preflight failed for policy `{policy_slug}`:");
    for item in unavailable {
        message.push_str("\n- ");
        message.push_str(&item.subject);
        message.push_str(": ");
        message.push_str(&item.reason);
        message.push_str("; ");
        message.push_str(item.guidance);
    }
    message
}

/// The operation set a published tool token requires (ADR 0034 §3).
const fn tool_operations(tool: PolicyTool) -> &'static [OperationKind] {
    match tool {
        PolicyTool::Ffmpeg => &[
            OperationKind::TranscodeVideo,
            OperationKind::TranscodeAudio,
            OperationKind::ExtractAudio,
        ],
        PolicyTool::Mkvtoolnix => &[OperationKind::Remux],
        PolicyTool::Ffprobe => &[OperationKind::ProbeFile],
    }
}

const fn guidance(tool: PolicyTool) -> &'static str {
    match tool {
        PolicyTool::Ffmpeg => {
            "run a node agent with an ffmpeg worker on this storage owner \
             (voom agent documentation)"
        }
        PolicyTool::Mkvtoolnix => {
            "run a node agent with an mkvtoolnix worker on this storage owner \
             (voom agent documentation)"
        }
        PolicyTool::Ffprobe => {
            "run a node agent with an ffprobe worker on this storage owner; remove any \
             probe_file deny"
        }
    }
}

#[cfg(test)]
#[path = "tool_preflight_test.rs"]
mod tests;
