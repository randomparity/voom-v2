# Container media worker deadlines (#907)

## Problem and authority

Issue #907 identifies worker deadlines shorter than the container launcher's 60-second
setup/cleanup/launch allowance, and optional PCM help failures become absent capabilities.
The operator decided: “Use per-worker configuration so one node can mix native and container workers”.
The frozen charter is issue #907 WORK:SCOPE q907-a5edf49d.

## Design

Use a shared `MediaToolProfile` enum (`native`, `container`, default native) in
worker-protocol startup policy. Each node worker's existing `dependencies` gains
`ffmpeg_profile` and `ffprobe_profile`. These select the corresponding launcher independently;
this matters when a native FFmpeg and container ffprobe share one worker. Reject unknown
profiles, container profiles without their dependency path, and container profiles on an
accelerated worker: existing backend graphs assume 15-second command stages, and replacing
one with a 90-second stage exceeds that preserved aggregate startup contract. No binary-path sniffing and no broad environment inheritance.

ChildSpec retains these typed values through supervision. The node explicitly supplies
`VOOM_FFMPEG_PROFILE` and `VOOM_FFPROBE_PROFILE` alongside the existing dependency paths,
including explicit native values, only for present dependencies. Workers parse these narrow process-boundary selectors.
Local control-plane FFmpeg startup parses the same selectors from its process environment,
validates before recovery, self-heal or durable registration, including a container profile
conflicting with an inherited accelerator selector, and supplies the captured values explicitly to its child;
this local entry point starts one worker per invocation. Non-media bundled processes retain
their native startup bounds: the generic worker_process launch path currently serves only
artifact verification, so it gains no unrelated container allowance.

A container command gets 90 seconds: the launcher operation allowance of 60 plus 30 for the
short media command. Native preflight remains 15 seconds, native ffprobe version 4 seconds,
and native ffprobe execution 30 seconds. Container FFmpeg readiness encloses four FFmpeg
commands and one ffprobe command at their selected preflight limits, plus 5 seconds of
coordination. Container ffprobe readiness encloses its selected version check plus 5 seconds.
Native supervisor defaults stay 10 seconds (node/local) and 5 seconds (generic bundled).
Existing NVIDIA/VAAPI/VideoToolbox contracts stay authoritative and unchanged.

For optional Matroska help, an I/O timeout fails preflight with the complete command label
and timeout. The command deadline includes output EOF after direct-child exit; a descendant
holding a pipe cannot turn an expired probe into a successful empty help response. A container command failure also fails preflight, retaining launcher stderr.
A successful help response without the option means unsupported PCM. A native non-timeout
failure retains its existing observable optional-capability fallback for compatibility.
The standalone ffprobe version reader drains stdout/stderr while the child runs so verbose
launcher diagnostics cannot fill a pipe and turn an exit into a false timeout. Retain only
a bounded stdout prefix for the version line and a bounded stderr tail, marking truncation,
while continuing to drain. The absolute version deadline also covers descendant-held EOF
after a successful direct-child exit. Timeout still terminates/reaps the child and does not
wait for descendant pipes.
No retry is added; existing ETXTBSY handling is unchanged.

Path-only FFmpeg preflight APIs retain native policy. Only the process-environment entry
point parses selectors once and passes typed profiles into the selected software runner.
Backend helpers continue to use native path-only preflight. Profile parsing has one OsStr
value parser shared by process and injected-pairs constructors; invalid values fail before
dependency execution. Semantic policy travels separately from test clock durations.

The bootstrap gets per-launcher profile flags and writes each profile into only workers that
use that dependency. Its scan and compliance-execute waits use a bounded explicit CLI timeout
(default 900 seconds for a container-selected stack, otherwise native 60 seconds);
explicit per-invocation overrides are accepted. Scan --no-wait and administrative commands keep
60 seconds. This is the subprocess ceiling, independent of the CLI scan polling cap.
This is a harness bound, not a claim that arbitrary media jobs finish within it. For container-selected stacks only, provisioning and post-node-launch readiness receive
separate startup-timeout phases. Provisioning defaults to 500 seconds; post-launch readiness
defaults to the selected concurrent child probe graph plus worker proofs, activation,
heartbeat, six serial first-attempt readiness publications and a final two-command poll plus any in-flight worker-list snapshot.
That is 896 seconds for both container tools (821 for container FFmpeg only, 596 for container
ffprobe only). Explicit startup-timeout values override both phases, including shorter values;
the maximum remains 900 seconds. The second phase starts immediately before node launch,
after checking that provisioning has not expired. The shell adapter encloses both maximum
phases plus polling margin only for an explicit container invocation; native stacks retain
the existing one-phase 500-second startup and 510-second adapter defaults. The adapter recognizes
every unambiguous profile-flag abbreviation accepted by argparse, including split and equals
forms and last-value precedence; existing native argument grammar stays unchanged. A controlled clock
test proves provisioning cannot spend the
455-second all-container readiness allowance. During container startup, administrative
subprocesses receive at most the remaining phase time, and expiry is checked before accepting
a ready receipt. Native polling behavior is retained. Related
PCM callers select container profiles, including mixed native FFmpeg/container ffprobe cases.
Test-support readiness receives coordination margin so it encloses production readiness.
The direct container-worker-check runner also explicitly selects both installed profiles,
overriding ambient values. Bootstrap smoke generates its fixture with host-native FFmpeg
(native explicit overrides retained; container worker overrides use host PATH for fixtures).

Initial-startup signal and failure ordering stays unchanged on native, container and mixed
nodes. As documented in the node-agent runbook's Stop and upgrade section, a signal received
while children start is queued until startup finishes. Container FFmpeg can take 455 seconds
before readiness; that wait precedes the existing shutdown tail. The 45-second steady-state
stop floor does not apply to this pre-readiness phase. Cleanup ownership remains unchanged.
A bootstrap closing a pre-ready container node waits for its configured startup phase or
selected child readiness plus handshake/identity and the initial heartbeat and six serial
first-attempt readiness reports, whichever is longer, followed by the
existing 45-second shutdown allowance before escalation. Native nodes, already-ready nodes
and the API retain their existing 45-second close wait. This finite caller allowance covers
healthy queued startup; it does not change node cancellation or guarantee cleanup under
arbitrarily stalled infrastructure.
A mixed-node test verifies that queued stop does not preempt native or container startup.

## Success

- For the supported short launcher commands, selected worker limits exceed the 60-second
  operation allowance, and container-selected supervisor bounds enclose their selected serial
  probes. Native bounds remain deliberately unchanged and can fail at the supervisor first.
- A timed-out PCM help command cannot produce a ready worker with silently absent PCM.
- Default native and accelerator startup bounds remain unchanged.
- Two workers on one node can carry different profiles, unaffected by ambient selectors.
- The two PCM acceptance callers select their actual launchers and their CLI waits enclose
  the existing eight-command short audio-operation allowance (720 seconds).

## Failure model

1. Actors and deployments: local operators and CI on Linux/macOS; node-agent supervised
   native/container media workers, mixed workers, and local control-plane worker startup.
2. Invariants and assets: accurate PCM capability, actionable dependency errors, bounded child
   startup, explicit environment isolation, unchanged native/accelerator contracts.
3. Accepted failure classes: slow media processing beyond a configured execution/harness
   timeout fails normally; 90 seconds bounds short commands, not arbitrary encode duration.
   A native non-timeout optional-help failure retains the existing warning/fallback contract.
4. Covered elsewhere: launcher setup/cleanup and verify_pcm waits (#897/#908); NDJSON (#492);
   commit orchestration (#684); existing process drain/reap guards cover OS cleanup mechanics.
   Initial startup retains the published queued-signal contract; its possible container wait
   is documented rather than changing sibling lifecycle policy.

## Validation and rollback

Focused tests cover profile parsing/defaults, per-command and readiness arithmetic, native
bounds, mixed child environment propagation, invalid/accelerated config, muxer timeout versus
unsupported output, ffprobe selected deadlines, bootstrap command waits and generated config.
Run relevant crate tests, bootstrap/container selftests, required hooks, and `just ci`.
Clock-controlled phase tests, descendant-held muxer output, a verbose failing version child,
and a mixed-node stop queued until readiness cover the identified degraded paths. Native
integration fixtures explicitly select native timing even under a container parent selector. No Docker engine is needed for these deterministic regressions; real container acceptance is
reported separately if unavailable. Rollback to native deployment restores native executable paths together with native profile
selection. A binary downgrade also removes the new TOML fields, because the old reader denies
unknown fields. No storage changes occur.

Decision: ADR 0137 records profile ownership and deadlines.
