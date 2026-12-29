# Runbook: Pull-Based Node Agent

Run one `voom-node-agent` process on each remote worker host. The agent authenticates as
one pre-registered logical node, pulls leases from `voom-api`, and supervises the configured
out-of-process workers over loopback HTTP.

## Register the node and protect its token

On the control-plane host, initialize the database and register a remote node once:

```sh
export VOOM_DATABASE_URL=sqlite:///var/lib/voom/voom.db
voom node register --name media-node-1 --kind remote --heartbeat-ttl-seconds 30
```

The successful JSON envelope contains the node ID and the bearer token. The token is shown
only at registration. Transfer it through the deployment secret store, write it as a
mode-0600 file owned by the agent service account, and do not place it in process arguments,
logs, or the TOML document itself.

```sh
sudo install -o voom -g voom -m 0600 node-token /etc/voom/node-token
```

## Configure the agent

The configuration is strict TOML: unknown or duplicate fields, invalid bounds, relative
worker programs, dependency paths that are relative, missing, non-files, or non-executable,
duplicate worker names/capabilities, and empty capability lists stop startup. This example
reads the token from a file:

```toml
control_plane_url = "https://api.example.test:7443"
ca_cert = "/etc/voom/client-ca.pem"
node_id = 7
poll_interval_ms = 250
lease_ttl_seconds = 30
progress_idle_timeout_seconds = 120
shutdown_grace_seconds = 10
max_parallel_jobs = 2
node_token = { source = "file", path = "/etc/voom/node-token" }

[[workers]]
name = "probe"
program = "/usr/local/libexec/voom/voom-ffprobe-worker"
args = []
operations = ["probe_file"]
artifact_access = ["shared_mount"]
max_parallel = 2

[workers.dependencies]
ffprobe_bin = "/usr/bin/ffprobe"
```

`max_parallel_jobs` is how many jobs the node runs at once, across all its workers. It accepts
`1..=256` and defaults to 1, so without it a node runs one job at a time whatever its workers'
`max_parallel` values are. Raise it so that short jobs such as a remux do not wait behind an
encode, or so that a node with two GPUs uses both. Each worker's `max_parallel` and each
accelerator's `max_sessions` still apply below it. The number counts every kind of job alike:
with `max_parallel_jobs = 4` and a software video worker at `max_parallel = 2`, two encodes can
share the CPU, so keep that worker's own limit at what the host can carry.

The limit does not hold back a policy's `verify artifact` step: the control plane starts that
step and runs it with its own bundled worker. The step's lease can still be recorded against a
node's `verify_artifact` worker. It then counts toward that node's limit while it runs, so the
agent may wait for it before taking more work.

The agent sends the value when it starts, and each start replaces the previous one. Restart the
agent to apply a change; removing the setting returns the node to one job. Upgrade the control
plane before raising the value: a control plane that predates the setting refuses the agent's
activation.

Before downgrading either side, set the value to 1 and restart the agent, then remove the
line. An older agent refuses to start with the unknown setting, and an older control plane
keeps using the last value it stored.

An accelerator-bound `transcode_video` worker adds explicit media-tool dependency paths and
one tagged descriptor beneath that worker. The descriptor pins the exact startup-probe result
that activation stores only on the `transcode_video` capability row in
`worker_capabilities.hardware` and `extra.accelerator`; identity is a full GPU UUID, lowercase
PCI address, or host resource ID, never a device ordinal or render-node path:

```toml
[[workers]]
name = "ffmpeg-vaapi"
program = "/usr/local/libexec/voom/voom-ffmpeg-worker"
args = []
operations = ["transcode_video"]
artifact_access = ["shared_mount"]
max_parallel = 2

[workers.dependencies]
ffmpeg_bin = "/usr/bin/ffmpeg"
ffprobe_bin = "/usr/bin/ffprobe"

[workers.accelerator]
backend = "vaapi"
pci_address = "0000:f4:00.0"
device_name = "Radeon Pro"
driver_version = "Mesa 26.1"
encoders = ["hevc_vaapi"]
decoders = ["hevc"]
max_sessions = 2
```

The same tagged contract accepts `nvidia` and `video_toolbox` descriptors with
their backend-specific identity and probe results. Workers declaring any FFmpeg operation
(`transcode_video`, `transcode_audio`, `extract_audio`, `check_finished_file`, or `take_pictures`)
require both `ffmpeg_bin` and `ffprobe_bin`. A worker with `score_quality` may name them, and the bundled FFmpeg
worker needs them; [another scorer](../quality-scorers.md) may not use FFmpeg at all. A worker whose only operation is
`score_quality` does not stop the agent when it fails to start or ends too often: the agent goes on
without it until its next start, and logs the reason. A standalone `probe_file` worker requires only `ffprobe_bin`. An NVIDIA
worker also requires `nvidia_smi_bin = "/usr/bin/nvidia-smi"`. The agent clears the child
environment, does not supply `PATH`, and injects only the absolute dependency paths needed
by that worker as `VOOM_FFMPEG_BIN`, `VOOM_FFPROBE_BIN`, and `VOOM_NVIDIA_SMI_BIN`.

For the optional PCM container profile, [install private paired tools](../../containers/ffmpeg/README.md#verify-and-opt-in)
as the worker account and put the returned absolute paths in `ffmpeg_bin` and
`ffprobe_bin`, and set `ffmpeg_profile = "container"` and `ffprobe_profile = "container"`
beside the corresponding paths in that worker's dependencies. Profiles default to `native`;
each worker and each tool can select independently, so native and container workers can
share a node. The installation captures the explicit engine context and copies
its runtime/configuration outside all media grants. Raw checkout launchers depend
on environment the agent intentionally clears; they are not deployment paths.
The agent explicitly injects only the profiles for that worker's declared dependencies.

A worker declaring `remux` requires `mkvmerge_bin`; the agent injects its absolute
path as `VOOM_MKVMERGE_BIN`. Existing remux configurations must add this dependency
before upgrading. Install MKVToolNix on the agent host and configure its actual
executable location, for example:

```toml
[[workers]]
name = "remux"
program = "/usr/local/libexec/voom/voom-mkvtoolnix-worker"
args = []
operations = ["remux"]
artifact_access = ["shared_mount"]
max_parallel = 2

[workers.dependencies]
mkvmerge_bin = "/usr/bin/mkvmerge"
```

Dependency settings are operation-specific: `mkvmerge_bin` is rejected on workers
that do not declare `remux`. A worker declaring additional operations must also
provide those operations' required dependencies. No ambient `PATH` is forwarded.

The agent passes only stable accelerator identity and `max_sessions` selection values to
the child. The child probes that device and returns structured readiness metadata; every
descriptor field must match the configuration before the agent reports ready. Descriptor
strings are public hardware facts, limited to 256 UTF-8 bytes without control characters;
each collection is limited to 64 unique entries; and the encoded descriptor is limited to
3072 bytes. Do not put credentials, filesystem paths, tokens, or operator-private labels in
descriptor fields. Unknown fields, duplicate or oversized collections, identity/token
mismatches, unstable identities, and session capacity outside `1..=16` fail configuration,
activation, or child startup.

An environment-backed secret is also supported:

```toml
node_token = { source = "env", name = "VOOM_NODE_TOKEN" }
```

Use the environment form only when the service manager injects secrets without exposing
them in unit files or diagnostics. The agent trims one trailing newline from either source
and rejects embedded newlines.

Remote control-plane URLs must use HTTPS. `ca_cert` adds a private/custom CA while retaining
certificate and hostname verification. Cleartext HTTP is accepted only for an explicit
loopback host, for local testing; there is no insecure remote override.

### Bind and activate owned storage roots

Register roots for this logical node before starting its agent. Add each root's exact
registered provider locator to the configuration; replace the example values with the
registration results:

```toml
[[storage_roots]]
storage_root_id = 12
provider_locator = "/srv/media/input"
```

Startup canonicalizes and opens these directories on the owner host and submits their
filesystem identities through authenticated node activation. The control plane checks
ownership and the registered locator, then activates the roots, incarnation and workers
in one transaction. A missing directory, mismatched owner/locator or retired root rejects
activation. Storage-root bindings require nonzero unique IDs and are limited to 64.

The list is the complete root manifest for the new incarnation. Previously active owned
roots omitted from it become unavailable. Before upgrading an existing agent, include
the input, staging, output and backup roots it must continue serving. Worker-only nodes
may use an empty list. Restart the agent after changing bindings; startup validation
does not implement continuous filesystem monitoring.

### Probe hash reuse

`probe_hash_reuse` is a top-level boolean, `false` when absent:

```toml
probe_hash_reuse = true
```

With it on, each scan probe sends the owner hash's ctime and file key as a guard
(ADR 0120). On native Linux btrfs, tmpfs, XFS and extent-mapped ext4 files, the probe
worker compares size, mtime, ctime and file key before and after ffprobe. Matching
facts avoid two full reads and scan evidence records `"hash_source": "reused"`.
Ext2, ext3, ext4 files without a confirmed extent flag, unlisted filesystems and
non-Linux hosts use both full reads. The ext4 and XFS admission evidence covers two
kernels and one default format per filesystem. [ADR 0145](../adr/0145-ext4-xfs-probe-hash-reuse.md)

A guard difference records the file without identity. The next scan re-observes it.
A same-size edit in the same ctime tick, or a forged ctime, can leave probe facts describing
other bytes. The transform input's full hash still refuses to act on such a file. Turning the
setting off and restarting the agent is the rollback.

**Rollout status.** The #794 rollout gates G1–G9 pass on their stated criteria (G5's ext4
arm used a FUSE stand-in), so enabling the setting is now the operator's decision. With reuse
on, the earlier btrfs local pass took 224 s instead of 673 s, at 1.00× physical reads. See the
[rollout report](../media-evidence-rollout-report.md) for the per-gate evidence and the
transcode defects found on the canary
([#832](https://github.com/randomparity/voom-v2/issues/832),
[#833](https://github.com/randomparity/voom-v2/issues/833)). Those defects are not in the
reuse path, but they were not reproduced with the setting off.
Then roll it out in this order:

1. Upgrade the control plane, every node agent and every bundled worker to the same
   release with the setting off (protocol 6 is a flag day; see
   [release process](../release-process.md)).
2. Turn it on for one owner node with eligible files. Restart that agent and scan a root.
   On ext4, `lsattr <file>` shows `e` for a file that uses extents.
   For an eligible, unchanged file, check `scan_observations.evidence_json` for
   `"hash_source": "reused"`. Recomputed rows omit the hash source.
3. Widen to the remaining owners whose files you want to probe with guarded reuse.
4. To roll back, turn it off and restart the agent. The next scan writes recomputed
   rows. Rows that already say `reused` stay valid evidence. Once they exist, a binary
   downgrade below protocol 6 is unsupported (ADR 0120 contract 9).

The repository's local acceptance bootstrap also requires Python 3 (`just setup`
already provisions Python 3.13), FFmpeg/FFprobe and MKVToolNix on the
owner host. Build the API, node agent and bundled workers as well as the CLI. Its
registration token lives only in a private temporary credential outside retained
evidence and is removed when that bootstrap stops.

## Start and supervise

Validate the installed binary version and start the foreground process under a supervisor:

```sh
voom-node-agent --version
voom-node-agent --config /etc/voom/node-agent.toml
```

Startup creates a fresh random incarnation and activates the declared workers
as not ready. It sends the first node heartbeat while children start. Only
after every child binds, returns matching accelerator metadata when configured,
completes the exact-version handshake, proves its identity, and finishes
dependency preflight does the agent persist readiness and begin lease
acquisition. The control plane accepts readiness only for the authenticated
node's current incarnation and worker while its heartbeat is fresh. A child
crash persists not-ready before lease settlement and restart, then persists
ready after the replacement repeats every startup proof and before acquisition
resumes. Starting a second agent for the same node atomically supersedes the
first incarnation. The superseded process is fenced from heartbeat, readiness,
acquire, and terminal mutations and exits unsuccessfully; do not configure two
instances as an availability pair.

Node heartbeats run independently from child startup and lease dispatch. Every held lease
also has its own heartbeat, which stays active until completion/failure is acknowledged.
`progress_idle_timeout_seconds` starts when a worker is dispatched and resets only after a
valid NDJSON progress frame. Silence, malformed frames, a child exit, or a protocol failure
settles the lease with the corresponding failure class: `WORKER_CRASH` when a signal ended the
worker or the tool it ran, and `MALFORMED_WORKER_RESULT` when the worker sent wrong data. The
message of a crashed tool names the tool and the signal.

Two cases look like a crash and are not reported as `WORKER_CRASH`. FFmpeg catches `SIGTERM`, the
signal of a plain `kill`, and ends with an ordinary error status. In the media container profile a
tool that was ended by a signal exits with status 128 plus the signal number. Both are reported
like any other error exit of the tool, most often as `EXTERNAL_SYSTEM_UNAVAILABLE`.

After a child exits, the agent stops every tool the child left running, such as FFmpeg.
It then persists not-ready, cancels and
settles that child's held leases before attempting a restart. Three consecutive
startup failures exhaust the restart budget, retire the incarnation with
`child_restart_exhausted`, and make the agent exit unsuccessfully. A child that
starts cleanly and then crashes is bounded separately: more than three crashes
within sixty seconds exhausts the same budget, so a worker that dies on every
dispatch cannot respawn indefinitely. Let the service supervisor apply its
normal process-level restart/backoff policy.

## Behavior when the control plane is unreachable

The agent does not keep working against a control plane it cannot reach. If no lease
heartbeat succeeds within `lease_ttl_seconds`, it fences that lease locally and stops the
dispatch rather than racing the control plane's redispatch of the same ticket. If no node
heartbeat succeeds within the incarnation TTL, the agent treats the incarnation as lost and
exits unsuccessfully. Both deadlines match the ones the control plane applies, so a
partition ends with the node idle rather than executing work a second node has taken over.

## Inspect operation

Run inspection commands on the control-plane host against the same database:

```sh
export VOOM_DATABASE_URL=sqlite:///var/lib/voom/voom.db
voom node show --node-id 7
voom node incarnation list --node-id 7 --limit 20
voom worker list --status active
voom worker list --status retired
voom scheduler decisions list --limit 20
```

The incarnation list is newest first. A normal replacement shows the new incarnation as
`active` and the prior one as `superseded`; a normal stop records `retired` with
`graceful_shutdown` and retires its workers.

## Stop and upgrade

SIGINT or SIGTERM stops acquisition, fails held leases as `user_cancellation`, closes and
reaps every child (killing one after `shutdown_grace_seconds` if necessary), and deactivates
the incarnation.

**This bound covers the shutdown sequence, not agent startup.** A SIGINT or SIGTERM arriving while
the agent is still starting children — an accelerator worker's probe alone can take five minutes — is
queued and acted on once startup finishes, and the sum below starts from there. Size the stop
timeout for a stop issued during steady state, and expect a stop issued seconds after a start to
need longer.

Each child and its tools run in a process group of their own, so the keys of a terminal reach only
the agent. Ctrl-C during startup therefore waits as described above. Ctrl-Z pauses only the agent:
its children keep running while its leases expire, so do not use it.

A worker using both container media tools can spend up to 455 seconds in its initial
preflight before readiness; a standalone container ffprobe worker has 95 seconds. A queued
stop waits for that startup before the shutdown tail begins. The acceptance bootstrap gives
pre-ready container nodes an enclosing startup-plus-shutdown close allowance; its native and
already-ready close waits retain the existing 45 seconds.

**Configure the supervisor stop timeout to at least 45 seconds.** The node agent accepts
`shutdown_grace_seconds` from 1 through 18. Its bounded shutdown tail is
`shutdown_grace_seconds + 26` seconds: 2 × 10 s for the lease-settlement and deactivation
control-plane waits, 1 s to collect a killed child's exit status, and a 5 s backstop margin.
The last reports of tool runs are sent within the deactivation wait and add nothing to it. After a
fatal error the agent makes no deactivation call but can still wait up to 5 s for these reports,
which is also within the tail.
The maximum accepted grace therefore produces a 44 s tail, ordered one second before the
supported supervisor deadline. The example configuration above (`shutdown_grace_seconds = 10`)
has a 36 s tail but uses the same fixed supervisor setting.

Set the timeout explicitly rather than relying on a distribution default. For systemd, configure
`TimeoutStopSec=45s` or greater and verify the effective unit value with
`systemctl show -p TimeoutStopUSec voom-node-agent.service`. A lower timeout is unsupported:
`SIGKILL` can land mid-shutdown before the incarnation is marked retired. A worker that needs more
than 18 s of polite shutdown must change its shutdown behavior; raising `TimeoutStopSec` does not
make a larger grace value an accepted node-agent configuration. See
[ADR 0088](../adr/0088-bounded-node-agent-shutdown.md) and
[ADR 0090](../adr/0090-bound-node-agent-grace-to-supported-stop-timeout.md).

The first operator signal always begins or acknowledges ordered shutdown, even when an internal
fatal error or restart-budget exhaustion already began it; that unconsumed first signal never
forces settlement or deactivation. Only a genuine second operator signal, after the first has
been consumed, cancels blocked lease settlement or deactivation and makes the process exit
unsuccessfully. A shutdown blocked on an unresponsive control plane no longer needs that second
signal: the deadline abandons it and the process exits unsuccessfully on its own, reporting the
deadline rather than a signal. Either way a forced shutdown can leave the incarnation or lease terminal state for TTL
expiry/recovery to reconcile.

**A `graceful_shutdown` retirement is not proof that the incarnation's leases were settled.**
When the deadline abandons settlement, the agent still attempts the deactivation, so the
incarnation can be recorded `retired` with reason `graceful_shutdown` while the leases it held
were abandoned mid-settlement and stay live until the lease TTL expires. Nothing in the
incarnation record distinguishes that from a clean stop. The signals are the agent's non-zero
exit and its stderr naming a shutdown budget — and the agent logs nothing else, so a supervisor
that records only exit status keeps no trace of which it was. When reading incarnation history,
check for held leases rather than inferring them from the reason.

**A child is not always reaped by the agent, and nothing logs it when it is not.** Two paths
leave a worker process behind: a child the kernel cannot kill is abandoned 1 s after `SIGKILL`,
and if the whole sequence overruns its bound the agent aborts mid-reap and the child is
`SIGKILL`ed without its grace. In both cases the process is reparented to init, the error the
supervisor returns is discarded, and the agent does not log it — so after an unexplained stop,
or any exit reporting a shutdown budget or the tail bound, check for leftover worker processes
holding a GPU, a mount, or a port before starting a replacement agent. See
[ADR 0088](../adr/0088-bounded-node-agent-shutdown.md).

**A commit already promoting bytes is not interrupted by the signal, but it is not exempt from
the bound either — and raising the stop timeout will not help it.** The agent stops driving
commit intents as soon as it sees the signal, and a drive that has already journaled its
`applying` receipt is left to finish. If the whole sequence reaches its `shutdown_grace_seconds`
+ 26 bound first, the agent gives up and that drive is abandoned. Promotion is a copy and two
hashes of the artifact's bytes, so for a large artifact that is the likely outcome. The bound is
the agent's own, so a longer supervisor stop timeout does not extend it. Until an abandoned
drive is recovered, its record holds the artifact's commit slot and the next commit to that
artifact is refused.

**Finding the affected artifacts takes a search, and the agent cannot narrow it for you.** An
abandoned drive leaves the commit record `pending`, so `voom artifact show` reports the artifact
as `staged` — indistinguishable from an ordinary staged artifact — and nothing is in
`recovery_required` yet. That state is what `recover-commit` *sets*, not a state to wait for.
After any stop that reports the tail bound:

1. `voom artifact list --state staged` for the candidate set.
2. For each candidate, check the target path's directory for a `.voom-tmp.`-prefixed sibling.
   One is positive evidence that a promotion was interrupted. Its absence proves nothing — a
   drive abandoned before the copy began leaves no sibling and is wedged just the same.
3. `voom artifact recover-commit --artifact-handle-id <id>` on each candidate. It reports
   whether the commit can be finished or needs a human, and it is the only thing that will tell
   you which of the candidates was actually mid-commit.

The agent does not log the abandoned drive and the backstop error names no artifact, so this search is the
whole detection path. Keep the candidate set small by not stopping an agent during a large
commit when that is avoidable.

**A commit that the control plane refuses does not stop the agent.** When the lease of a job ends
while its result is being committed, that job fails and the agent logs the warning
`commit_intent_set_aside` with the `intent_id` and the reason. It goes on with its other work and
leaves this commit alone. A commit that the agent had started (receipt `applying` or `applied`)
cannot be finished after that: `voom artifact recover-commit` returns `CONFLICT` ("lease N is …, not
held" or "requires an operator"), and later runs refuse the same source file with "multiple live rooted
source locations". The source file itself is unchanged. Give the commit up:

1. Read the `intent_id` from the warning and look up its artifact with a read-only query:

   ```sh
   sqlite3 -readonly /var/lib/voom/voom.db \
     "SELECT artifact_handle_id FROM artifact_commit_intents WHERE id = <intent_id>;"
   ```

2. `voom artifact recover-commit --artifact-handle-id <handle> --abort-intent <intent_id>`. It ends the
   commit, marks the artifact `failed` and touches no file. It is refused while the lease of the job is
   still held, because the commit can then still be finished.
3. The command warns that a new file can be at the target path and prints that path, normally below
   `.committed/` in the staging root. VOOM does not record that file and does not delete it. Check it and
   delete it yourself if you do not need it. It does not block the next run, which writes to another
   path. If the agent was still copying, the file can appear a little later. The staged copy it was made
   from also stays in the staging root.

A later run then converts the source file again and uses new names
([ADR 0139](../adr/0139-operator-abort-receiptless-commit.md)).

For an output of an audio extraction, use the group procedure below instead. Once the lease of the job
has ended, it releases a group whatever its started members reported.

**An extraction group that can never finish is released as a whole, never member by member.**
The outputs of one audio extraction share one commit group. `recover-commit` on a member only
ever finishes the entire group, and `--abort-intent` refuses group members. When `recover-commit`
on a member keeps returning `CONFLICT` with `extraction recovery requires the entire live
prepared operation` or `extraction recovery has an unresolved member; no outputs published` —
for example because the source was retired, its root went inactive or the extraction's claim
expired, or because the agent stopped while promoting the group's members — the group holds its
members' commit slots until it is abandoned.

**If the lease of the job has ended** (the job failed, or its agent has been stopped for longer than the
lease lasts), no agent can finish the group or report on its targets, also not a restarted one. Skip to
step 1 below; the command accepts the started members and warns about the paths where files can be.

**While the lease is held**, after that refusal, leave the node agent that owns the
group's root running for at least one poll interval: it re-observes every `recovery_required`
member and records whether its target is present. Then stop that agent, confirm no older agent
process for that node is still alive and that the group's library root is mounted (an empty
mount point reads as an absent target), and abandon promptly:

1. Read the group's operation id and dispatch generation from the `recover-commit` refusal,
   which ends `(operation <id>, generation <n>)`. To re-check a group's current state, or when
   the refusal was recorded before the message named them, look it up from any member's
   artifact handle with a read-only query:

   ```sh
   sqlite3 -readonly /var/lib/voom/voom.db \
     "SELECT o.id, o.dispatch_generation, o.state FROM audio_extract_operations o
      JOIN audio_extract_operation_outputs x ON x.operation_id = o.id
      WHERE x.artifact_handle_id = <handle>;"
   ```

2. `voom artifact abandon-extraction-group --operation-id <id> --dispatch-generation <generation>`.
   On success it aborts every member intent, fails every member commit, retires live staging
   pins and marks the operation `abandoned`, in one transaction, and lists every member as
   `failed`. For each started member the command warns that a new file can be at the target path and
   prints that path. VOOM does not record that file and does not delete it, and there can also be a
   `.voom-tmp.` sibling beside it. With the library root mounted, check each path, and delete the file or
   move it away before the next run: a rerun of the extraction can use the same path again and gets stuck
   if other bytes are there. If the agent was still copying, the file can appear a little later. The
   staged copy it was made from also stays in the staging root. The abandoned operation releases its output target paths, so a later re-plan of
   the same extraction is admitted as a new operation under a fresh key
   ([ADR 0150](../adr/0150-reextract-after-abandoned-extraction.md)).

Every refusal changes nothing:

| Error | Meaning | Next step |
|---|---|---|
| `NOT_FOUND` naming the operation | no such operation id | re-run the lookup |
| `CONFLICT` "… is not a prepared or recovery_required group at generation N" | the generation is not current, or the group is not `prepared`/`recovery_required` | re-run the lookup: `abandoned` means it is already done, `committed` means it finished; otherwise retry with the current generation |
| `CONFLICT` "extraction member intent N is not abandonable … (state T, receipt R, supplemental S)" | a member is already completed; or the lease of the job is still held and the member carries a node receipt, and its owner's latest re-observation did not find its target absent with no temp sibling | while the lease is held, by supplemental `S`: `None` — wait one poll interval of the running agent and retry; `applied` or `mismatched` — the target holds bytes, see below; `outcome_unknown` — a `.voom-tmp.` sibling sits beside the target, so a copy may still be in flight. `recover-commit` cannot resolve any of these. If the agent was stopped or restarted it cannot report any more: stop it, wait until the lease has ended and retry |
| `CONFLICT` "… staging location epoch changed" | a member's staging file changed since prepare | investigate the staging file; not abandonable as is |
| `DB_UNREACHABLE` | the catalog contradicts itself (for example an output with no commit) | stop and investigate the named rows; do not edit them to force abandonment |

While the lease of the job is held, a member whose node receipt is `applying` with no further result is
admitted once its owner has re-observed the target as absent with no temp sibling, the same evidence on
which standalone `recover-commit` re-drives a commit
([ADR 0151](../adr/0151-abandon-group-on-target-absent-evidence.md)). After the lease has ended, every
member that is not completed is admitted. A member that the control plane refused before it started is
`aborted` already and does not keep the rest of the group from being abandoned.

While the lease is held, no command abandons a group whose member's target holds bytes (`applied` or
`mismatched`) or has a `.voom-tmp.` sibling. Stop the owning agent, confirm that no older agent process
for that node is alive, wait until the lease has ended and run the procedure above. Then handle each
path that the command names:

- **The bytes came from this extraction (`applied`).** The group never published them, so the catalog
  does not track them, and no command publishes one member alone. Move the file out of the library root
  (keep a copy); a later run writes the output again.
- **The target holds different bytes (`mismatched`).** Those bytes did not come from this extraction.
  Inspect the file and keep it if you need it, outside that target path.
- **A `.voom-tmp.` sibling.** It is what is left of an unfinished copy. Remove it once no older agent
  process for that node is alive.

Do not copy staged bytes onto a target by hand, and do not edit catalog rows.

A signal that arrives while the agent is still retrying activation against an unreachable
control plane stops it immediately and exits successfully. No child has started at that
point; if an earlier activation attempt did land, heartbeat expiry reconciles it.

The schema change for this release is a pre-release flag day, not a rolling mixed-version
upgrade:

1. Stop the agents and API, then take the WAL-aware SQLite backup described in
   [migration-rollback.md](migration-rollback.md).
2. Install the matching `voom`, `voom-api`, `voom-node-agent`, and worker binaries on every
   host before changing the database.
3. Run `voom init` once with the new CLI to apply migrations.
4. Start `voom-api`, verify `/health`, then start each node agent and inspect its incarnation
   and workers.

Do not run old binaries against the migrated database. Rollback is paired: stop the new
processes, restore both the prior binaries and the pre-upgrade database backup, then start
the prior deployment. Restoring only one side is unsupported.

The control plane and node agents also refuse each other across a protocol version
([ADR 0123](../adr/0123-control-plane-node-agent-protocol-match.md)). An agent newer or older
than its control plane exits at activation, before it takes any lease, with one of these errors:

- `unsupported protocol version: offered=<agent>, expected <control plane>` or
  `missing x-voom-protocol-version` — the control plane refused the agent;
- `control plane speaks protocol <n>; this node agent speaks protocol <m>` or
  `control-plane response omitted x-voom-protocol-version` — the agent refused the control
  plane.

Either way, install the control plane and agent binaries from the same release. Do not retry
the agent against the mismatched control plane.

## Current boundary

This agent supplies authenticated pull execution, fencing, heartbeats, child supervision,
and explicit artifact-access-plan forwarding. Issues #418 through #425 remain future
byte-local work: node-owned root persistence and resolution, scan/hash/probe conversion,
transform and backup conversion, storage-owner commit, and removal of transitional
control-plane filesystem access are not available through this agent yet. Do not infer
owner-local path resolution or byte transfer from `shared_mount` declarations.
