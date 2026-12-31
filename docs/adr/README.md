# Architecture Decision Records

Each ADR captures one architecturally significant decision: its context, the
decision, its consequences, and the alternatives considered and rejected. They
are append-only — supersede an ADR with a new one rather than rewriting history.

| ADR | Title |
|---|---|
| [0001](0001-durable-jobs-over-events.md) | Durable jobs route work; events record facts |
| [0002](0002-out-of-process-workers-only.md) | All providers are out-of-process workers from day one |
| [0003](0003-sqlx-and-tokio-foundation.md) | sqlx + tokio as the async storage foundation |
| [0004](0004-sibling-unit-tests.md) | Sibling unit tests with `cargo-llvm-cov` and SonarCloud |
| [0005](0005-plan-phase-entry-point.md) | Per-phase planner entry point `plan_phase` |
| [0006](0006-workflow-summary-schema.md) | Durable workflow-summary schema and repository shape |
| [0007](0007-phase-barrier-coordinator.md) | Phase-barrier coordinator owns one job and drives the existing executor |
| [0008](0008-per-phase-report-regenerated-against-refreshed-facts.md) | Per-phase compliance report is regenerated against post-commit refreshed facts |
| [0009](0009-resume-opens-new-job-reconciles-prior-rows.md) | Resume opens a new job and reconciles against the prior job's per-(file, phase) rows |
| [0010](0010-compliance-report-job-read-mode.md) | `compliance report` gains a read-only `--job-id` post-run mode |
| [0011](0011-audio-transcode-plannability-vs-preservation.md) | Audio-transcode plannability does not gate on per-stream preservation facts |
| [0012](0012-paused-time-db-pool-guard.md) | Guard against pairing tokio paused time with the real SQLite pool in tests |
| [0013](0013-payload-evolution-contract.md) | Durable JSON payloads evolve under a deny-unknown-fields contract |
| [0014](0014-database-error-source-chain.md) | Preserve the `sqlx::Error` source chain in `VoomError::Database` |
| [0015](0015-control-plane-module-decomposition.md) | Decompose oversized control-plane modules along cohesion seams |
| [0016](0016-worker-protocol-exact-version-match.md) | Worker protocol enforces an exact version match, no skew window |
| [0017](0017-verify-artifact-dsl-operation.md) | `verify artifact` compiles and plans, execution wiring deferred |
| [0018](0018-terminal-failure-issue-auto-open.md) | Terminal-failure tickets auto-open a `terminal_failure` issue in the transition transaction |
| [0019](0019-commit-gate-lineage-commit-check.md) | Lineage-commit safety-gate check runs in the prepare transaction |
| [0020](0020-eac3-audio-transcode-target.md) | E-AC-3 audio transcode target and deterministic audio bitrate |
| [0021](0021-language-filter-untagged-and-zero-match-semantics.md) | Language-filter semantics for untagged tracks and zero-match keeps |
| [0022](0022-sidecar-role-classification.md) | Stem-prefix sidecar classification for V1 asset ingest |
| [0023](0023-filter-addressed-track-defaults-and-ordering.md) | Filter-addressed track defaults, track-level ordering, and forced flag |
| [0024](0024-malformed-media-and-hardlink-facts.md) | Malformed-media failure class and hardlink inode facts |
| [0025](0025-backup-worker-and-backup-before-mutation-gate.md) | Real backup worker, durable backup records, and a backup-before-mutation gate |
| [0026](0026-audio-synthesis-downmix.md) | Audio track synthesis (downmix companion) |
| [0027](0027-library-root-and-scan-configuration.md) | Library and library-root configuration, root-scoped scan, and fail-closed disabled roots |
| [0028](0028-scheduling-and-safety-policy-crud.md) | Scheduling policy and safety policy CRUD, and the fail-closed safety gate |
| [0029](0029-external-system-registration-health-and-sync.md) | External-system registration, health, path mappings, and read-only sync |
| [0030](0030-issue-action-cli.md) | Issue action CLI: operator read + transition surface |
| [0031](0031-keyset-cursor-pagination.md) | Keyset cursor pagination for durable-row inspection commands |
| [0032](0032-video-and-quality-scoring-profile-management.md) | Video profile and quality-scoring profile management |
| [0033](0033-toxiproxy-network-resilience-harness.md) | Toxiproxy network-resilience harness at the worker-protocol boundary |
| [0034](0034-policy-tool-requirements-use-worker-capabilities.md) | Policy tool requirements use worker capabilities |
| [0035](0035-typed-policy-execution-defaults.md) | Published policy config lowers to typed execution defaults |
| [0036](0036-authoritative-stream-condition-facts.md) | Evaluate stream conditions from authoritative snapshot facts |
| [0037](0037-durable-file-run-starts-for-resume.md) | Persist per-file run starts for resume reconciliation |
| [0038](0038-carry-inherited-phase-outcomes-for-run-if.md) | Carry inherited phase outcomes for per-file run gates |
| [0039](0039-isolate-continued-ticket-failures-per-file.md) | Isolate continued ticket failures per file |
| [0040](0040-structured-remux-attachment-selection.md) | Resolve remux attachments from structured provider facts |
| [0041](0041-deterministic-multi-output-audio-extraction.md) | Deterministic multi-output audio extraction descriptors |
| [0042](0042-atomic-audio-extraction-publication.md) | Publish audio extraction outputs as one recoverable operation |
| [0043](0043-recoverable-audio-synthesis-lineage.md) | Publish synthesized audio companions with recoverable stream lineage |
| [0044](0044-preserve-v2-track-filter-escape-semantics.md) | Preserve V2 quoted track-filter escape semantics |
| [0045](0045-linearize-lineage-validation-with-phase-ticket-creation.md) | Linearize lineage validation with phase ticket creation |
| [0046](0046-cancel-jobs-without-dispatching-new-work.md) | Cancel jobs without dispatching new work |
| [0047](0047-policy-verification-is-a-durable-read-only-phase.md) | Policy verification is a durable read-only phase |
| [0048](0048-durable-sliding-file-window.md) | Coordinate policy execution through a durable sliding file window |
| [0049](0049-accelerator-devices-are-worker-resources.md) | Accelerator devices are worker resources |
| [0050](0050-node-owned-storage-and-byte-blind-control-plane.md) | Node-owned storage and a byte-blind control plane |
| [0051](0051-videotoolbox-is-a-host-scoped-accelerator-resource.md) | VideoToolbox is a host-scoped accelerator resource |
| [0052](0052-vaapi-device-identity-and-probe-proven-capability.md) | VAAPI device identity is the PCI address, and capability is probe-proven |
| [0053](0053-artifact-access-mode-is-core-domain-vocabulary.md) | Artifact access mode is core domain vocabulary |
| [0054](0054-control-plane-api-process-owns-tls-and-draining.md) | The control-plane API process owns TLS and graceful draining |
| [0055](0055-node-owned-roots-and-relative-file-locations.md) | Node-owned roots and provider-relative file locations |
| [0056](0056-bound-ffprobe-version-probing-inside-worker-startup.md) | Bound ffprobe version probing inside worker startup |
| [0057](0057-node-incarnations-and-atomic-worker-declaration.md) | Node incarnations atomically declare supervised workers |
| [0058](0058-production-observed-node-agent-lifecycle-tests.md) | Observe node-agent lifecycle ordering through production paths |
| [0059](0059-bounded-jittered-control-plane-client-retries.md) | Bound and jitter control-plane client retries by default |
| [0060](0060-explicit-node-agent-shutdown-signal-phase.md) | Track node-agent shutdown signal phase explicitly |
| [0061](0061-shared-check-constraint-bypass-helper.md) | Shared test helper for SQLite check-constraint bypasses |
| [0064](0064-centered-jitter-for-node-agent-periodic-schedules.md) | Center node-agent periodic jitter on the existing interval |
| [0065](0065-bound-node-activation-admission-and-pruning.md) | Bound node activation admission and prune history explicitly |
| [0066](0066-observe-graceful-shutdown-as-one-bounded-lifecycle.md) | Observe graceful shutdown as one bounded lifecycle |
| [0067](0067-durable-scan-sessions-and-completion-gated-reconciliation.md) | Durable scan sessions and completion-gated reconciliation |
| [0068](0068-serialize-sqlite-migration-application.md) | Serialize SQLite migration application with a held write lock |
| [0069](0069-byte-work-tickets-declare-canonical-artifact-access.md) | Byte-work tickets declare canonical artifact access |
| [0070](0070-resolve-owner-local-artifact-access.md) | Resolve and gate owner-local artifact access |
| [0071](0071-persist-owner-local-scheduling-evidence.md) | Persist owner-local scheduling evidence |
| [0072](0072-atomically-acquire-owner-local-byte-work.md) | Atomically acquire owner-local byte work |
| [0073](0073-terminal-safe-owner-local-acquisition-replay.md) | Terminal-safe owner-local acquisition replay |
| [0074](0074-fenced-node-local-commit-intents.md) | Fenced node-local verification and commit intents |
| [0075](0075-node-local-location-handle-media-dispatch.md) | Node-local location-handle media dispatch |
| [0076](0076-owner-node-policy-tool-readiness.md) | Owner-node policy tool readiness |
| [0077](0077-owner-node-scan-execution.md) | Owner-node scan execution |
| [0078](0078-runtime-resolved-ffmpeg-series.md) | chaos-e2e resolves its ffmpeg release series at runtime |
| [0079](0079-deterministic-test-temp-root.md) | Deterministic test temp root |
| [0083](0083-read-then-write-transactions-begin-immediate.md) | Read-then-write transactions begin immediate |
| [0085](0085-contention-tests-at-the-use-case-level.md) | Contention tests race at the control-plane use-case level |
| [0086](0086-transaction-openers-are-named-helpers.md) | Transaction openers are named helpers |
| [0087](0087-cancellation-safe-begin-immediate.md) | Opening a `BEGIN IMMEDIATE` transaction is cancellation-safe |
| [0088](0088-bounded-node-agent-shutdown.md) | Node-agent shutdown has a wall-clock deadline |
| [0089](0089-heartbeat-watchdog-wins-equal-deadlines.md) | Heartbeat watchdog wins equal deadlines |
| [0090](0090-bound-node-agent-grace-to-supported-stop-timeout.md) | Bound node-agent grace to the supported stop timeout |
| [0091](0091-test-idempotency-at-the-remote-use-case-boundary.md) | Test idempotency at the remote use-case boundary |
| [0092](0092-synchronize-capacity-cancellation-tests-at-deferral.md) | Synchronize capacity-cancellation tests at deferral |
| [0093](0093-test-pool-saturation-with-queued-heartbeats.md) | Test pool saturation with queued heartbeats |
| [0094](0094-stress-one-node-session-with-many-runner-workers.md) | Stress one node session with many runner workers |
| [0095](0095-preseed-stress-recovery-with-process-crashed-attempts.md) | Preseed stress recovery with process-crashed attempts |
| [0096](0096-run-scheduled-resource-cells-on-isolated-runners.md) | Run scheduled resource cells on isolated runners |
| [0097](0097-pre-promotion-addresses-contained-by-their-own-root.md) | Pre-promotion artifact addresses are contained by their own storage root |
| [0098](0098-build-bundled-sqlite-without-memstatus.md) | Build bundled SQLite without the global memory-statistics mutex |
| [0101](0101-independent-required-source-checks.md) | Schedule source checks independently and require their results |
| [0102](0102-self-heal-retires-only-on-a-refused-endpoint.md) | Local-worker self-heal retires only on a refused endpoint |
| [0103](0103-durable-placement-state-for-committed-results.md) | Committed results carry a durable placement state |
| [0105](0105-child-written-executable-fixtures.md) | Write executable fixtures in child processes |
| [0106](0106-atomic-owner-root-activation.md) | Activate owner roots atomically with a node incarnation |
| [0107](0107-normalize-known-operations-during-scheduling.md) | Normalize known operations during scheduling |
| [0108](0108-candidate-count-suppression-identity.md) | Candidate counts qualify scheduler suppression identity |
| [0109](0109-owner-media-publication-and-group-completion.md) | Owner media publication and grouped completion |
| [0110](0110-synthesized-audio-companions-are-non-default.md) | Synthesized audio companions are non-default |
| [0111](0111-primary-audio-compatibility.md) | Primary audio compatibility is ensured before placement |
| [0112](0112-bounded-http-request-ingestion.md) | Bound worker HTTP request ingestion before append |
| [0113](0113-ac3-audio-constraints.md) | Bound AC-3 settings and check encoder availability per operation |
| [0114](0114-lossless-audio-facts-contract.md) | Resolve bounded lossless integer audio facts per stream |
| [0118](0118-automatic-lease-recovery-and-scan-terminality.md) | Automatic lease recovery and scan terminality |
| [0119](0119-container-pcm-muxing.md) | Preserve PCM layout with an opt-in FFmpeg container |
| [0120](0120-phase-specific-media-evidence.md) | Phase-specific media identity evidence |
| [0122](0122-bounded-probe-snapshot.md) | Bound the probe snapshot below the worker frame cap |
| [0123](0123-control-plane-node-agent-protocol-match.md) | Control plane and node agent enforce an exact protocol version match |
| [0125](0125-attached-pictures-are-remux-attachments.md) | Classify attached pictures as remux attachments |
| [0126](0126-abandoned-media-evidence-workers.md) | Abandon timed-out media evidence workers |
| [0127](0127-content-normalization-failures.md) | Content normalization failures affect one file |
| [0128](0128-bounded-worker-error-diagnostics.md) | Bound external worker error diagnostics |
| [0129](0129-cover-art-transcoding.md) | Preserve cover art during video transcoding |
| [0130](0130-eac3-preserved-audio-contract.md) | Preserve channels during E-AC-3 transcoding | accepted |
| [0131](0131-explicit-media-snapshot-refresh.md) | Explicit scans refresh media snapshots while retaining historical pins |
| [0132](0132-per-file-scan-publication.md) | Publish agreed scan evidence at batch acceptance | Proposed |
| [0137](0137-per-worker-media-launcher-deadlines.md) | Per-worker media launcher deadlines | Accepted |
| [0139](0139-operator-abort-receiptless-commit.md) | Operator abort of a named receiptless commit intent | Accepted |
| [0143](0143-interrupted-promotion-recovery.md) | Recover interrupted terminal-artifact promotion |
| [0144](0144-batch-time-scan-publication.md) | Publish verified scan evidence when its batch is accepted | Accepted |
| [0145](0145-ext4-xfs-probe-hash-reuse.md) | Guarded scan-probe hash reuse on native ext4 and XFS |
| [0146](0146-malformed-media-control-plane-error.md) | Carry malformed media as a control-plane error value | Accepted |
| [0147](0147-declared-write-root-is-the-resolved-destination.md) | Byte-work declarations write to the resolved destination root | Accepted |
| [0148](0148-terminal-abandoned-extraction-operation.md) | Terminal abandoned state for extraction operations | Accepted |
| [0149](0149-lease-free-undecodable-ticket-failure.md) | Fail an undecodable ready workflow ticket without a lease | Accepted |
| [0150](0150-reextract-after-abandoned-extraction.md) | Re-extract outputs after an abandoned extraction operation | Accepted |
| [0151](0151-abandon-group-on-target-absent-evidence.md) | Abandon an extraction group on target-absent evidence | Accepted |
| [0152](0152-delete-destructive-commit-gate.md) | Delete the destructive commit gate and its persisted state | Accepted |
| [0156](0156-working-spec-retention.md) | Retain working specs for about 60 days under docs/workflow/specs | Accepted |
| [0157](0157-store-pool-and-tx-boundary-types.md) | Opaque StorePool and StoreTx boundary types in voom-store | Accepted |
| [0158](0158-vaapi-ten-bit-encode-proof.md) | VAAPI 10-bit encode is probe-proven and recorded additively | Accepted |
| [0159](0159-owner-node-hardware-assignment.md) | Assign accelerators when an owner node acquires a transcode | Accepted |
| [0160](0160-worker-configuration-failure-class.md) | Report worker configuration errors under their own failure class | Accepted |
| [0161](0161-local-paths-in-failure-reasons.md) | Failure reasons may contain local paths | Accepted |
| [0162](0162-nvenc-uploads-system-memory-frames.md) | NVENC takes frames from system memory | Accepted |
| [0163](0163-owner-node-removes-worker-staging-files.md) | The owner node removes a worker's staging output when its step ends | Accepted |
| [0164](0164-video-stream-facts.md) | Policies can test facts about the video stream | Accepted |
| [0165](0165-output-depth-and-level-are-decided-at-planning.md) | Output bit depth and codec level are decided at planning | Accepted |
| [0166](0166-filtered-exists-and-titled-commentary.md) | Conditions can test for a matching track | Accepted |
| [0167](0167-record-every-tool-run.md) | Every FFmpeg, FFprobe and mkvmerge run is recorded | Accepted |
| [0168](0168-record-decisions-and-tag-conversions.md) | Decisions are recorded and converted files are tagged | Accepted |
| [0169](0169-deinterlace-files-marked-interlaced.md) | A profile can deinterlace files that are marked interlaced | Accepted |
| [0170](0170-encoder-settings-with-one-meaning.md) | Encoder settings mean the same on every encoder | Accepted |
| [0171](0171-encoder-options-from-a-tested-list.md) | Options of one encoder come from a tested list | Accepted |
| [0172](0172-one-more-attempt-after-a-crash.md) | Try a step once more after a crash | Accepted |
| [0173](0173-a-failed-audio-step-starts-over.md) | A failed audio step starts over in a new folder | Accepted |
| [0174](0174-a-video-step-can-keep-the-original.md) | A video step can keep the original | Accepted |
| [0175](0175-size-limit-for-converted-files.md) | A size limit for converted files | Accepted |
| [0176](0176-find-the-setting-for-a-wanted-quality.md) | Find the encoder setting for a wanted quality | Accepted |
| [0177](0177-goals-and-gpu-first.md) | Goals, and the GPU first | Accepted |
| [0178](0178-added-audio-tracks-are-not-repeated.md) | Added audio tracks are not repeated | Accepted |
| [0179](0179-a-frozen-tool-is-stopped.md) | A frozen tool is stopped after ten minutes | Accepted |
| [0180](0180-nvenc-gets-a-stated-bitrate-limit.md) | NVENC gets a stated bitrate limit | Accepted |
| [0181](0181-no-backup-option-and-a-holding-folder.md) | No backup option, and a holding folder that scans leave out | Accepted |
| [0182](0182-delivered-files-keep-the-original-title.md) | Delivered files keep the title of their original | Accepted |
| [0183](0183-check-a-finished-file-against-its-original.md) | Check a finished file against its original | Accepted |
| [0184](0184-replace-originals-with-a-holding-folder.md) | Replace originals with their converted files, and hold the originals | Accepted |
| [0185](0185-delete-held-originals-after-a-waiting-time.md) | Delete held originals after a waiting time, and replace originals during a run | Accepted |
| [0186](0186-discard-stale-disk-connections.md) | Discard stale disk connections after rollback | Accepted |
| [0187](0187-inventory-first-scans.md) | Inventory before media verification | Proposed |
| [0188](0188-inventory-membership.md) | Save membership after a complete inventory | Proposed |
| [0189](0189-scorers-are-workers.md) | Scorers of picture quality are workers | Accepted |
| [0190](0190-apply-include-and-exclude-patterns.md) | Scans apply the include and exclude patterns of a root | Accepted |
| [0191](0191-rebuild-film-pictures.md) | Rebuild the pictures of a film when the policy asks for it | Accepted |
| [0192](0192-verification-requests.md) | Store verification intent separately from scan attempts | Proposed |
| [0193](0193-inventory-drains.md) | Record inventory publishers and validate current selection | Proposed |
