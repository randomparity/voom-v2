# ADR 0137: Per-worker media launcher deadlines

## Status

Accepted

## Context

The container media launcher has a 60-second short-operation allowance, while worker
preflight and ffprobe limits are 4–30 seconds (#907). FFmpeg startup runs five serial
commands; the node-agent clears child environments. Installed wrapper scripts carry
the container configuration internally, so dependency paths do not identify the profile.
The operator chose per-worker configuration to permit mixed native/container workers.

## Decision

Add default-native ffmpeg_profile and ffprobe_profile to each node worker's typed
dependencies. The shared worker-protocol startup policy owns native/container vocabulary
and command/readiness arithmetic. The node supplies explicit per-tool profile selectors
across its cleared child environment; it does not inherit ambient profile selections.
Local worker invocations use the same narrow selectors, captured before registration.

A short container command has a 90-second worker limit (60 launcher plus 30 command).
Container FFmpeg readiness encloses four selected FFmpeg probes and one selected ffprobe
probe plus 5 coordination seconds; container ffprobe readiness encloses its version probe
plus 5. Native and accelerator deadlines remain unchanged. Container acceleration is
rejected: the tools support CPU execution only, and even a container ffprobe replaces a
15-second stage with 90 seconds beyond the preserved backend aggregate budget.

A muxer-help timeout fails preflight, rather than being classified as unsupported PCM.
Container probe failures preserve launcher diagnostics. Successful help without the option
continues to mean unsupported; native non-timeout optional failures retain warning/fallback.
The standalone version reader drains output while polling to preserve verbose failures.
Initial startup cancellation on a mixed/container node runs bounded child cleanup before
normal node deactivation under the existing whole shutdown backstop. Native-only startup
ordering is unchanged. For container-selected stacks the acceptance harness budgets
provisioning and post-spawn readiness separately and bounds whole execution separately from
administrative calls. Native harness defaults remain unchanged.
No retries or launcher setup/cleanup changes are introduced.

## Consequences

Mixed workers and mixed FFmpeg/ffprobe dependencies retain explicit independent budgets.
Operators selecting container launchers must also select their profiles. Defaults preserve
existing configurations. A container worker may legitimately need 455 seconds to become ready;
enclosing acceptance waits must account for that bound. No durable schema changes are needed.

## Considered & rejected

- **Raise every timeout.** judgment: obscures native and accelerator contracts and increases
  their failure latency without serving native execution.
- **One node-wide profile.** judgment: prevents the operator-requested mixed deployments.
- **Infer from wrapper paths.** verified: containers/ffmpeg/install.py at e8e87c68 generates
  arbitrary-destination shell wrappers; `sed -n '108,132p' containers/ffmpeg/install.py`
  shows configuration exported inside the wrappers, inaccessible to the supervisor.
- **Keep existing bounds.** verified: #907 documents the observed slow-container failure;
  its Expected criteria require either enclosing launcher bounds or retaining diagnostics.
