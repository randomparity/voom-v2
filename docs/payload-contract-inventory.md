# Durable Payload Contract Inventory

This inventory is the completeness record for the durable JSON evolution contract in
ADR 0013. It covers the SQLite schema through logical migration `0038` (physical version 3)
and separates payloads by
their current enforcement state.

A durable JSON value is in one of three states:

1. **Enforced typed root.** Production code deserializes the value into a Rust type. Every
   reachable named-field `Deserialize` struct rejects unknown fields, tagged enums use
   newtype variants, and a behavioral test proves rejection.
2. **Safe by construction.** Production code deserializes the value, but its complete shape
   contains only scalar elements, ID newtypes, tuple newtypes, or unit enums. There is no
   named-field surface on which serde could silently drop a field.
3. **Passthrough JSON.** Production code retains the value as `serde_json::Value`; no typed
   deserialization boundary exists.

The guard in `scripts/check-payload-deny-unknown.sh` scans the defining files listed in
`scripts/payload-contract-scope.txt`. A new typed durable root must be added to both this
inventory and that scope file.

## Enforced typed roots

| Durable column | Read boundary | Typed root and closure | Current contract |
|---|---|---|---|
| `events.payload` | `voom-store/src/repo/audit/events.rs` | `Event` and the content structs in all ten `voom-events/src/payload/*.rs` families | Event content structs reject unknown fields. The tagged `Event` enum uses newtype variants. |
| `artifact_commit_records.report` at `$.rooted_target` | `voom-store/src/repo/media/artifacts/commits.rs::pending_commit_target` and `voom-control-plane/src/artifact/commit/mod.rs::rooted_target_from_commit_report` | Both `PersistedRootedTarget` read-boundary structs | The persisted storage-root ID and provider-relative locator reject unknown fields at both commit finalization and recovery boundaries. Other report keys remain passthrough. |
| `artifact_verifications.report` at `$.remote_completion` and `$.owner_probe` | `artifact/publication/mod.rs::read_owner_verification_in_tx` and `artifact/publication/reuse.rs` | `RemoteMediaCompletionContext`, `SourceLocationFence`, `OwnerProbeEvidence`, `ProbeFileResult`, `ObservedFileFacts`, plus the `OwnerObservedEvidence` and operation-specific worker-result closure inside the original result | Both new evidence objects reject unknown fields. Original result observations and worker results are narrowed before publication or reuse; missing or corrupt owner evidence is never a manual-artifact fallback for an associated audio operation. Snapshot maps retain provider extensions while their required container, stream identity and media facts are validated (ADR0109). `ProbeFileResult.hash_source` is never written here: output probes send no reuse guard (ADR 0120). |
| `worker_capabilities.extra` at `$.accelerator` | `video_hardware.rs` | `VideoAcceleratorDescriptor` and the NVIDIA, VAAPI, and VideoToolbox descriptor closure | Every stored descriptor is `backend` tagged and every descriptor struct is strict. The VAAPI descriptor's `encode_pixel_formats` is additive: absent means `["nv12"]` and it is omitted when it equals that, so only a device that proved `p010` writes the key (ADR 0158). The NVIDIA descriptor follows the same rule with `["yuv420p"]` and `yuv420p10le` (ADR 0165). Other keys in `extra` remain passthrough. |
| `worker_capabilities.extra` at `$.quality_metrics` | `video_hardware.rs::metric_proof` | A list of `QualityMetric` names | Written when a worker is ready, only for `transcode_video` (ADR 0176). An absent key means that the worker was never ready. An unknown name is a metric that no target of this version asks for. |
| `tickets.result` at `$.quality` | `artifact/publication/mod.rs::require_tool_runs_in_tx` and `cases/media/explain.rs` | `QualityReport` with `QualitySamples`, `QualityTry`, `QualityEncode` and `QualityScores` | Absent for work without a quality target. The report and its parts reject unknown fields (ADR 0176). |
| `tickets.payload` | `ticket_payload.rs::parse_ticket` | `WorkflowTicketPayload`, `EffectiveTiming`, `ArtifactAccessDeclaration` and its target content structs (`StorageRootAccess`, `FileLocationAccess`, `ExistingArtifactAccess`, `PlannedArtifactAccess`, `ArtifactAccessEntry`) | The workflow envelope, timing fields, and the artifact-access declaration are strict. `rendered_payload` and `source_file` remain intentionally opaque inside that envelope. `ArtifactAccessDeclaration` routes its `Deserialize` through the same validating constructor as construction, so entry order, rights order, and multiplicity are wire contract too (ADR 0069). |
| `tickets.result` | compliance and workflow ticket-result decoders; `plan/expansion.rs::scanner_files` | `ExecuteExtractAudioOutputReport`, `ComplianceLegacyAudioExtractResult`, `PolicyVerificationTicketResult` | Published and historical typed result forms reject unknown fields. Recovery-only subpayloads remain opaque. A scan result's `files[]` is narrowed on the read side (ADR 0069): each entry must be an object carrying a non-zero `file_location_id`, and the former bare-string form is rejected, because a string names no location for a byte-touching child to declare. No production row is affected — no shipped plan carries a `ScanLibrary` node — but the accepted shape changed, so it is recorded here. |
| `audio_extract_operations.worker_result` | staged extraction recovery in `audio/mod.rs` | `ExtractAudioResult` and its output, stream, and observed-facts closure | Stored worker results use the worker-protocol wire contract and reject unknown fields throughout the closure. Optional observed sample rate/format/precision preserve old rows (ADR 0114). |
| `audio_synthesis_operations.worker_result` | staged synthesis validation and recovery in `audio/mod.rs` | `TranscodeAudioResult` and its stream, disposition, and observed-facts closure | Stored worker results use the worker-protocol wire contract and reject unknown fields throughout the closure. Optional observed sample rate/format/precision preserve old rows (ADR 0114). |
| `audio_extract_operation_outputs.result_facts` | `audio/mod.rs::recovery_output_input` | `ObservedFileFacts` | Recovery facts reject unknown fields before they can drive a resumed commit. |
| `policy_versions.compiled_json` | `plans.rs::deserialize_stored_compiled_policy` | `CompiledPolicy` and its compiled operation, filter, condition, value, profile, diagnostic, span, and provenance closure | Tagged variants use strict content structs, including the additive `ensure_audio_compatibility` and `place_audio_compatibility` operations (ADR 0111). Intentionally opaque metadata and provenance maps remain `JsonValue`. |
| `tickets.payload` at `$.rendered_payload.media_dispatch.settings.compatibility` and persisted rendered plans | Audio dispatch binding and `artifact/publication/mod.rs::stored_compatibility_settings` | `AudioCompatibilitySettings`, protocol `CompatibilityStreamIdentity`, and planner `AudioCompatibilityDescriptor` / `CompatibilityStreamIdentity` | Optional compatibility mode is additive and strict throughout its retained-stream inventory. Corrupt persisted settings are database errors. Existing absent-field dispatches retain their serialization. The additive remux `audio_head_stream` uses the existing strict `RemuxStreamRef`; result `channel_layout` is optional for existing synthesis evidence. |
| `remote_idempotency_keys.response_json` | `remote_idempotency.rs::reserve_or_replay_in_tx` / `lookup_replay_in_tx`, then route-specific replay decoders | `RemoteMutationReplay`, `RemoteAcquireOutcome`, execution heartbeat/complete/fail outcomes, scan start/batch/failure outcomes, `RemoteLeaseDispatch`, `RemoteArtifactAccessPlan`, and `CommitGroupCompleteOutcome` / `CommitGroupResult` | Envelope status values are `ok` and `error`; acquire outcomes are `idle`, `no_candidate`, and `leased`. Mutation routes decode stored `data` into their route-specific strict outcome. Strict wire structs preserve the public domain enums while rejecting unknown fields. |
| `artifact_access_plans.access_evidence` | `voom-store/src/repo/media/artifact_access_plans.rs::row_to_plan` | `OwnerAccessEvidence`, `ArtifactAccessDeclaration`, and `RootEpoch` | Selection-time owner-local proof rejects unknown fields, unknown targets, negative epochs, non-canonical epoch order, and epoch sets that do not match the declaration's roots (ADR 0071). |
| `scheduler_decisions.access_evidence` | `voom-store/src/repo/execution/scheduler_decisions.rs::row_to_decision` | `DecisionAccessEvidence` (`owner`/`rejected`) over `OwnerAccessEvidence` / `AccessRejectionEvidence` | Tagged evidence enum rejects unknown variant names; owner evidence only on selected decisions, rejected evidence only on unsupported-artifact-access rejections (repository-enforced); decode failures are database errors (ADR 0071). |
| `artifact_commit_intents.expected_facts`, `artifact_commit_intents.receipt`, `artifact_commit_intents.supplemental_receipt` | `voom-store/src/repo/media/artifact_commit_intents.rs::row_to_intent` / `decode_receipt_column` | `CommitExpectedFacts`, `CommitReceipt` (`ApplyingReceipt`, `AppliedReceipt`, `MismatchedReceipt`, `OutcomeUnknownReceipt`) | Pinned expected facts and node-reported receipts reject unknown fields; the internally tagged receipt enum routes each variant through a strict wire struct and unknown vocabulary is a database error (ADR 0074). |
| `scan_observations.evidence_json` | `voom-store/src/repo/scan/sessions.rs::decode_observation_row`, batch route `typed_observation` in `voom-api/src/scan.rs` | `ScanObservationEvidence`, `ScanSidecarEvidence`, and `FileKeyFacts` (voom-core) | Agreed hash+probe identity evidence rejects unknown fields, non-`blake3:` digests, unknown sidecar roles, malformed blake3 hex, and the per-observation 64-sidecar / 64 KiB bounds (ADR 0077). NULL records existence without publishing identity. The optional `hash_source` (`reused`, ADR 0120) is present only when a guarded scan probe reused the owner hash and is omitted when the probe recomputed it, so recomputed rows keep their earlier bytes. Decode failures are database errors. |
| `inventory_groups.sidecars_json` | Dormant until #1366 | Ordered list of `InventoryMember` (voom-core/src/taxonomy/scan_evidence.rs) | Strict metadata for a saved group. The group validator checks each locator, role, size, identity and modification time (ADR 0188). |

### Event families and audit boundary

`SqliteEventRepo::append_in_tx` is the single durable event emission path. Reads reconstruct the
tagged `Event` value in `repo/audit/events.rs` before deserializing it. The strict content structs
therefore protect the audit log at both the emission taxonomy and historical-read boundary.

The enforced families are:

- artifact lifecycle;
- execution lifecycle;
- external systems;
- media identity;
- policy;
- scan sessions;
- storage roots;
- system;
- use leases;
- workers.

The enum itself is adjacently tagged. Strictness belongs on each newtype variant's content struct,
where serde enforces it, rather than on the tagged enum.

#### Event payload domain typing

Event payloads carry the existing `voom-core` ID newtypes wherever the field identifies one
durable entity. The serde-transparent IDs preserve the historical JSON number representation:

- execution events use `JobId`, `TicketId`, `LeaseId`, and `WorkerId`;
- worker events use `NodeId`, `NodeIncarnationId`, and `WorkerId`; incarnation lifecycle
  status and reason fields use their closed `voom-core` vocabularies;
- media-identity events use the matching work, variant, bundle, file, evidence, snapshot, and
  worker IDs;
- artifact events use the matching execution, file, snapshot, bundle, handle, location,
  verification, commit-record, worker, and use-lease IDs;
- use-lease events use `UseLeaseId` and `FileLocationId`;
- external-system events use `ExternalSystemId` and `ExternalSystemLinkId`.
- scan request transitions use `ScanRequestId`, `StorageRootId`, `ScanRequestStatus` and optional `ScanSessionId` and `TicketId`.
- scan-session events use `ScanSessionId`, `StorageRootId`, and `ScanSessionStatus`.

`IdentityEvidenceRecordedPayload.assertion_type` uses `AssertionKind`. Its canonical JSON remains
the existing snake-case token, and deserialization now rejects tokens outside that complete
vocabulary.

The following event fields intentionally remain primitive:

- `target_id` and `scope_id` are polymorphic; their companion type field determines the entity;
- capability, grant, artifact-lineage, bundle-member, lineage, and dispatch-attempt IDs have no
  matching `voom-core` newtype;
- provider names and versions, external references, reason and error text, job kinds, artifact
  lineage operations, and status values without a shared complete enum remain open strings.

These source-level type changes require no historical-data migration: canonical serialization is
unchanged, and the strict content structs continue to reject unknown fields.

### Workflow and remote-execution payloads

Workflow ticket payloads enforce their routing envelope while keeping worker-specific rendered
payloads opaque. Ticket results enforce the result forms that the control plane reads back.

Remote idempotency records have two typed layers. `RemoteMutationReplay` enforces the outer
`status` envelope, and the route decoder enforces the `data` value for that route. A replay that
cannot be decoded is repointed to a terminal error so the completed mutation is never executed
again. Migration `0033` adds `scheduler_decision_id: 0` to older acquire outcomes, making all
stored acquire replay data conform to the current typed shape. Scan-session start, observation
batch, and failure routes persist and decode distinct strict outcome structs; their input request
hashes and observation details are not copied into replay responses.

### Policy payloads

`CompiledPolicy` is the root of the largest typed closure. Its tagged enums use distinct strict
content structs, including all compiled operations, track filters, conditions, and values.
`VideoProfileRef` retains its compatibility visitor; inline profiles delegate to strict
`VideoProfileSettings`, and named profiles resolve to strict `TranscodeVideoProfile` values.

## Durable wire evolution

Migration identifiers identify the durable schema transitions that make the current reader safe.

| Migration | Durable change | Current read contract |
|---|---|---|
| `0063` | Admits `film` in `video_profiles.deinterlace`. | `DeinterlaceMode` gets the value `film`. Existing rows and inline-profile identities do not change. An older binary refuses the migrated database. |
| `0055` | Adds `video_profiles.encoder_options`, a JSON object of names and values. | `encoder_options: EncoderOptions` is additive; absent means none, is omitted when serialized, and affects inline-profile identity only when it is not empty. Names and values are checked against the list of the encoder. |
| `0054` | Adds `video_profiles.tuning`, a JSON object. | `tuning: EncoderTuning` is additive; absent means that the encoder chooses, unset fields are omitted when serialized, and only set fields affect inline-profile identity. |
| `0053` | Adds `video_profiles.deinterlace`. | `deinterlace: DeinterlaceMode` is additive; absent means off, is omitted when serialized, and affects inline-profile identity only when it is `auto`. |
| `0033` | Adds a missing `scheduler_decision_id` to historical remote acquire replay outcomes. | `RemoteAcquireOutcome` always receives the field; `0` identifies a replay written before scheduler-decision persistence. |
| `0032` | Adds nullable `video_profiles.qp` and makes `video_profiles.preset` nullable. | `qp: Option<u8>` is additive. The `preset` retype requires binary-before-database upgrade ordering. Absent optional fields remain omitted from canonical inline-profile identity input. |
| `0031` | Adds `backend: "nvidia"` to stored accelerator descriptors that predate backend-neutral acceleration. | `VideoAcceleratorDescriptor` can deserialize every stored accelerator without shape sniffing. |
| `0030` | Adds nullable `video_profiles.bitrate_kbps` and an accelerator-claim backend. | `bitrate_kbps: Option<u32>` is additive and affects inline-profile identity only when present. |
| `0029` | Adds `video_profiles.cq` and `video_profiles.decode_backend`. | `cq: Option<u8>` is additive; absent decode mode means software and is omitted when serialized. |

`LocalWorkerBound.accelerator` is not durable, but it shares the backend-tagged
`VideoAcceleratorDescriptor` contract with stored worker capabilities. The control plane and bundled
worker are version-locked under ADRs 0002 and 0016, so a non-additive readiness-handshake change is
deployed as one binary set.

Accelerator capacity groups by the capability's stable token in `hardware[0]`. The descriptor
supplies `max_sessions`. A descriptor without a hardware token is `CONFIG_INVALID`; silently
treating it as zero capacity would hide a broken worker configuration.

## Safe by construction

These typed JSON values contain no reachable named-field struct and therefore need no guard entry:

- `OperationKind` values → unit enum;
- string and integer arrays in worker capabilities, worker grants, workflow summaries, and policy
  inputs → `Vec<String>` or `Vec<u64>`;
- `library_roots.include_globs`, `library_roots.exclude_globs`, and
  `library_roots.extension_allowlist` → `Vec<String>`;
- `artifact_handles.allowed_access_modes`, `artifact_access_plans.input_handles`, and
  `artifact_access_plans.output_handles` → `Vec<String>`.

## Guard scope

The scope file groups defining sources for these enforced closures:

- all ten event payload families and their `Event` root, including scan-session and
  storage-root lifecycle facts;
- artifact-commit rooted targets at the store and control-plane read boundaries;
- workflow ticket payloads, timing, and ticket results;
- remote idempotency envelopes and route-specific replay outcomes;
- durable audio worker results, recovery facts, and policy-verification result roots;
- compiled policy, video-profile, diagnostic, span, and provenance types;
- backend-neutral accelerator descriptors.

The guard rejects a named-field `Deserialize` struct without
`#[serde(deny_unknown_fields)]` and a tagged enum with inline struct variants. Behavioral tests
independently verify that unknown fields fail deserialization at each root and nested closure.

## Passthrough JSON

The following columns remain `JsonValue` at production read boundaries:

- `worker_grants.max_parallel`;
- `artifact_handles.source_lineage`;
- `artifact_commit_records.report` except `$.rooted_target`, and
  `artifact_verifications.report` except `$.remote_completion` and `$.owner_probe`;
- `audio_extract_operation_outputs.probe_payload`;
- `audio_synthesis_operations.probe_payload`;
- `audio_synthesis_companions.result_facts`;
- `external_systems.connection_profile`, `external_systems.rate_limit_config`;
- `quality_scoring_profiles.definition`, `quality_scores.dimension_scores`,
  `quality_scores.provenance`;
- `artifact_access_plans.evidence`;
- `workflow_summaries.per_operation`, `workflow_phase_summaries.report`,
  `scheduler_decisions.explanation_json`;
- `nodes.metadata`, `identity_evidence.provenance`, `media_snapshots.payload`;
- `identity_evidence.pinned_file_version_ids`, `identity_evidence.pinned_hashes`,
  `identity_evidence.pinned_locations`;
- `policy_media_snapshot_inputs.stream_summary`;
- `policy_identity_evidence_inputs.provenance`;
- `policy_bundle_target_inputs.artifact_expectation`;
- `policy_quality_profile_selections.dimension_weights`;
- `policy_issue_inputs.provenance`.

If production code starts deserializing one of these values into a typed root, move it to the
enforced or safe-by-construction section and update `scripts/payload-contract-scope.txt` when a new
defining file enters the strict closure.

Audio dispatch settings nested in durable rendered ticket payloads include optional
`LosslessAudioSettings` from `crates/voom-worker-protocol/src/audio_facts.rs` (ADR 0114).
The concrete nested struct denies unknown fields and defaults precision preference
absent. This adds no column. Optional output observations remain in the existing
`TranscodeAudioResult` closure; missing historical evidence is not archival proof.
