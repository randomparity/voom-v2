# Runbook: Operator Real-Media Execution

Run the real-media pipeline through an authenticated storage-owner node agent:
scan a library, author a policy, and execute remux-to-MKV + transcode-to-HEVC.
This is the operator procedure behind the Sprint 17 slice
(`docs/workflow/specs/2026-06-05-voom-sprint-17-slice-operator-execution-design.md`).

## Prerequisites

Use an initialized production node configuration from
[operator-node-agent.md](operator-node-agent.md), or the dedicated local acceptance
stack below. The local helper requires Python 3.13 or newer, `jq`, `ffmpeg`,
`ffprobe`, `mkvmerge`, and the repository's pinned Rust toolchain. Input, staging,
and output directories must be separate and must not contain one another.
Choose input media and output retention before starting; promotion is add-only.

For audio target bounds, encoder/build availability, generated-media proof and
copied-audio publication constraints, read the
[audio support matrix](../audio-support-matrix.md).

The bundled API automatically recovers remote authority while its listener runs.
It starts a recovery pass immediately, then waits five seconds after each pass;
passes run serially with a thirty-second deadline. Expired exhausted scan-routing
tickets fail their linked active scan sessions even when the owner remains healthy
and the scan idle deadline has not elapsed. Restarting the API also repairs active
sessions left behind by already-failed routing tickets. Recovery does not resume
expired work or weaken owner fencing.

Warnings `remote_recovery_failed` and `remote_recovery_timeout` carry a public error
code and retry on the next cadence. During storage failure or contention, recovery
has no unconditional wall-clock completion guarantee; investigate the database
when these warnings persist. API shutdown cancels its current recovery pass, and
the next start safely repeats recovery. Library users of `ControlPlane::open` or
router constructors remain passive: explicitly poll `voom_api::recovery::run`
under their service lifetime or invoke `remote_recover` themselves.

## Procedure

All commands emit a single JSON envelope on stdout; logs go to stderr.
`run-local` is the documented exception — its stdout is a two-line contract
(readiness line, then the retirement envelope on shutdown). See the
[run-local stdout contract](#run-local-stdout-contract) note below.

### 1. Build the local acceptance binaries

From the repository root:

```sh
cargo build -p voom-cli -p voom-api -p voom-node-agent -p voom-scan-worker -p voom-hash-worker \
  -p voom-ffmpeg-worker -p voom-ffprobe-worker \
  -p voom-mkvtoolnix-worker -p voom-verify-artifact-worker
export PATH="${CARGO_TARGET_DIR:-$PWD/target}/debug:$PATH"
```

`voom init` is the sole
schema-creation/migration entrypoint; the helper invokes it for a new database.
Other commands only connect to an existing database.

### 2. Start the authenticated local stack

In terminal A, choose a fresh acceptance work directory and existing input directory:

```sh
python3 scripts/acceptance-bootstrap.py serve \
  --workdir /var/tmp/voom-acceptance \
  --input /path/to/input \
  --staging /path/to/staging \
  --output /path/to/output
```

Keep stdin open. Wait for the single `status: "ready"` JSON record, which gives
`node_id`, `library_id`, worker IDs and the input/staging/output root IDs. The helper
registers the node and roots, sets staging/output defaults, starts the real API on
an allocated loopback port and starts the owner agent with six real workers. Readiness
requires authenticated activation of every configured root and all six active workers.
It stops before scanning if activation fails. This cleartext loopback stack is for
local acceptance; use the node-agent runbook's authenticated deployment for remote hosts.

In terminal B, use the same work directory and the node/root IDs from readiness:

```sh
export VOOM_DATABASE_URL=sqlite:///var/tmp/voom-acceptance/voom.db
export VOOM_LOCAL_NODE_ID=<node_id>
```

Exact local node identity is required for the current promotion path. Registration
stdout is captured in memory; the bearer goes into a private temporary credential
outside `bootstrap-evidence`, and is removed when the stack stops. Nonsecret evidence,
databases and media outputs remain for inspection. A fresh helper invocation requires
a fresh work directory; it does not resume an earlier registration.

For accelerated media execution, configure the authenticated owner agent's accelerator
manifest using [operator-node-agent.md](operator-node-agent.md). The local helper
accepts `--accelerator-json` from a successful bundled-worker readiness probe; the
VAAPI and VideoToolbox acceptance scripts demonstrate that setup. Separate standalone
`worker run-local` supervisors are used only for their dedicated supervisor checks.

An NVIDIA-bound worker advertises only GPU video work; it does not replace the
unbound worker needed by software profiles, audio transcoding, and extraction.
The session declaration is per physical UUID and must be in `1..=16`. Startup
pins CUDA visibility to that UUID, independently proves the FFmpeg PID-to-UUID
mapping, executes HEVC NVENC and per-decoder smoke probes, and proves the declared
concurrency before the worker becomes ready. A second live supervisor cannot
claim the same UUID.

Startup also tries one 10-bit (Main 10) HEVC encode. A device that fails it stays usable for
8-bit, and 10-bit jobs go only to devices that passed. Without `pixel_format`, a job keeps the
bit depth of its source, so 10-bit sources need a device that passed; if no worker did, their
jobs fail with `NO_ELIGIBLE_WORKER`.

If an advertised device disappears during a run, its tickets remain ready and
do not consume attempts for 15 minutes. A replacement worker for the same UUID
can resume them. Capacity saturation uses the shorter one-minute capacity wait.
If the 15-minute device-recovery window expires, the job fails with the hardware
token in the error while unrelated in-flight work is drained.

These windows apply to workers the control plane dispatches to itself. Work that runs
through a storage owner's node agent waits for that agent with no time limit. If its GPU
has been removed for good, cancel the job. A transcode that no worker declared by the
owner node could ever run fails with `NO_ELIGIBLE_WORKER` instead of waiting.

A step is tried once more in the same run when its worker or its media tool crashed
(`worker_crash`), or when its node went away and its lease expired. Any other failure is final at
once, and so is a second crash. To try such a file again, resume the job. The second attempt starts
the step again from the beginning; `voom file explain` shows both attempts.

A crash while the quality of a video is scored repeats only that score, once. `voom file explain` then
shows the crashed run in a step that succeeded. libvmaf 3.0.0 has a known fault that does this rarely.

The second attempt of a step on a storage owner's node waits for that node, also when its agent has
ended after too many crashes. Start the agent again. If the node is gone for good, cancel the job.

A crash is final when the finished output was already being published. An audio extraction or an added
audio track starts over in a new folder, `operation-…/generation-…` in the staging root. The folder
of the first attempt stays there when the node agent was killed or lost its lease. Once no job runs,
you can delete a `generation-…` folder that has a sibling with a higher number. Keep the highest one:
VOOM may still need it to finish publishing.

Such an audio step fails with `commit_failure` and "already dispatched and unfinished" when another
job is still working on the same output, or when an earlier job was stopped while it published it.
After a new scan, the message for an added track that was already being published is
"does not match persisted descriptors" instead.
Wait for that job, or settle its commit as described under
[Stop and upgrade](operator-node-agent.md#stop-and-upgrade).

To repeat the repository's real-device acceptance on every installed NVIDIA
accelerator:

```
scripts/accept-nvidia-video-acceleration.sh \
  GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee \
  GPU-ffffffff-1111-2222-3333-444444444444
```

The script runs the worker's identity/capability preflight and executes both
supported decode modes on each UUID, software and H.264 CUVID, each ending in HEVC
NVENC. The source's colour tags change partway through. AV1 NVENC is not part
of this slice; the worker may advertise AV1 CUVID decode only when that exact
device passes its startup probe.

That script runs the worker directly. To check NVENC through a storage owner's node
agent, including that the job is assigned the right GPU, run:

```
scripts/accept-nvidia-owner-node.sh \
  GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee \
  GPU-ffffffff-1111-2222-3333-444444444444
```

It transcodes generated media on each GPU with software and NVIDIA decode, and keeps its
evidence directory.

An NVIDIA worker still binds when a CUVID decode probe or the 10-bit encode probe fails; it
prints one line on stderr before `BOUND` and does not advertise that decoder or format:

| Diagnostic | What to do |
|---|---|
| `NVIDIA decode probe on UUID ... did not prove <decoder>: <reason>` | That decoder was not proven on this device and driver, so sources in that codec will not be hardware-decoded; they still transcode with software decode. Read the quoted FFmpeg reason and check the driver version after a driver update. |
| `NVIDIA encode probe on UUID ... did not prove yuv420p10le: <reason>` | The device gets no 10-bit jobs. To convert 10-bit sources on it anyway, set `pixel_format: yuv420p`, which makes the output 8-bit. |

#### AMD VAAPI HEVC encoding

Declare each VAAPI worker on the owner agent using its probed accelerator descriptor.
The configured identity is its **PCI address**.

Read the address off `lspci -D` (`0000:f4:00.0` is domain:bus:device.function,
lowercase hex). Configuration accepts that and nothing else — **not**
`/dev/dri/renderD128` and not an ordinal. Render-node numbers are assigned by
enumeration order and renumber across a reboot or a driver change; the PCI
address behind them cannot. Startup resolves
`/dev/dri/by-path/pci-<addr>-render`, reads the resolved node's own address back,
and refuses to start on a disagreement.

The worker's user must be able to open the render node. On Fedora that means
membership in `render`; some hosts own the node through `video` instead:

```
sudo usermod -aG render "$USER"   # log out and back in, or use `newgrp render`
ls -l /dev/dri/by-path/pci-0000:f4:00.0-render
```

The declared session count is per physical device and must be in `1..=16`
(default 1). Startup binds the node, probes an HEVC encode and one decode per
candidate codec on that node, and then holds the declared number of real-time
encode sessions open on it at once. Startup fails unless one observation shows
every session has produced its first frame while all of them are still running,
and the failure names the session that exited or never became live. VAAPI exposes
no session enumeration, so a failure cannot be attributed to a cause: lower the
declared count or retry when the device is known idle. The proof covers first
frames, not sustained throughput, so a device can still degrade under later load.
Real-hardware confirmation of this probe is a maintainer step on a VAAPI host.

A VAAPI-bound worker advertises only VAAPI video work; it does not replace the
unbound worker needed by software profiles, audio transcoding, and extraction.
The advertised hardware token is `vaapi:pci-<addr>`.

Running the bundled worker binary directly — as the acceptance script and the
tests do — uses these environment seams instead of the CLI flags:

| Variable | Meaning |
|---|---|
| `VOOM_VAAPI_DEVICE` | PCI address to bind, e.g. `0000:f4:00.0`. Required. |
| `VOOM_VAAPI_MAX_SESSIONS` | Declared concurrent sessions, `1..=16`, default 1. |
| `VOOM_DRI_ROOT` | Render-node root, default `/dev/dri`. |
| `VOOM_DRM_SYSFS_ROOT` | Sysfs DRM root for the address readback, default `/sys/class/drm`. |
| `VOOM_FFMPEG_BIN` / `VOOM_FFPROBE_BIN` | Override the tools the worker executes. |

##### HEVC encode needs a non-stock VA driver

Stock Fedora's `mesa-dri-drivers` advertises exactly **one** VAAPI encode
entrypoint: AV1. It cannot encode HEVC or H.264. HEVC encode requires RPM
Fusion's `mesa-va-drivers-freeworld`:

```
sudo dnf install mesa-va-drivers-freeworld
```

Do not assume a stock Fedora install can drive a `hevc_vaapi` profile — it
cannot, and the failure surfaces as `No usable encoding profile found`. AV1
encode and **all** hardware decode (`h264`, `hevc`, `av1`) work on stock Mesa.

Installing the freeworld package puts `/usr/lib64/dri-freeworld` on the global
library path and makes it the system-wide default; reverting needs an explicit
`LIBVA_DRIVERS_PATH=/usr/lib64/dri`. Advertised capability therefore tracks the
*loaded driver build*, which is invisible from the render node and from FFmpeg's
encoder list. That is why the worker proves each codec with a real encode at
startup and never caches the result across restarts: a host driver change can
move capability with no voom configuration change.

##### Main10 is probed at startup, and still accepted end-to-end

After the 8-bit (`nv12`) probe, the worker also tries one 10-bit (`p010`,
Main10) encode. If it succeeds the descriptor records `p010` in
`encode_pixel_formats` (ADR 0158). If it fails the device stays usable for 8-bit
and the worker prints `VAAPI encode probe on PCI address ... did not prove p010`
on stderr; that is not a startup failure. 10-bit jobs go only to devices that
proved `p010`.

##### A VAAPI profile cannot downscale

There is no verified `scale_vaapi` command shape in this slice, so a VAAPI
profile that sets `max_width`/`max_height` **fails, per file, on every source
that exceeds the cap** — where the equivalent software profile would downscale.
Both are ordinary policy fields, so this combination is easy to author by
accident. Either omit the dimension caps from a VAAPI profile, or scope it to
sources already within them. Silently ignoring the cap would emit output that
violates the profile, so the failure is deliberate.

##### `copy_compatible` genuinely stream-copies, and still needs the device

A `copy_compatible` VAAPI profile does perform a real `-c:v copy` when the source
already conforms: the worker compares the source's *file* pixel format against
the format the profile's surface would write, not against the surface name. The
worker still requires the VAAPI assignment for that copy, because the scheduler
leased that device for that ticket. Do not expect a copy-only VAAPI profile to
run on an unbound worker.

##### `pixel_format` is load-bearing on a VAAPI profile

`pixel_format` sets the bit depth of the output (`p010` is 10-bit, `nv12` is
8-bit), and a file with another depth does not count as done. Without it, each
output keeps the bit depth of its source (ADR 0165). It names a GPU **surface** format, while the
encoded file reports a **file** format:

| Profile `pixel_format` | `codec_profile` | The file ffprobe reports |
|---|---|---|
| `nv12` | `main` (or unset) | `hevc` / `Main` / `yuv420p` |
| `p010` | `main10` (or unset) | `hevc` / `Main 10` / `yuv420p10le` |

Both mismatched pairings are rejected when the profile is created, not at encode
time: `main` with `p010` (an 8-bit profile cannot carry a 10-bit surface) and
`main10` with `nv12`. `main10` with no `pixel_format` is rejected too: set
`p010`, or leave both out. Left to FFmpeg, each of them reports only `No usable
encoding profile found`.

##### With `decode: vaapi`, the surface must match the source's bit depth

A hardware-decoded source stays in GPU frames all the way to the encoder — that
is the point of the mode, and it is why the command carries no filter at all. So
nothing can convert the frame in flight, and the surface must already match the
source's depth. A profile that sets neither `pixel_format` nor `codec_profile`
matches `yuv420p` and `yuv420p10le` sources; others are blocked. Otherwise:

| Source | Profile |
|---|---|
| 8-bit (`yuv420p`) | `nv12` + `main` |
| 10-bit (`yuv420p10le`) | `p010` + `main10` |

A mismatch is refused before FFmpeg runs, naming both formats. Left to FFmpeg it
reports only `No usable encoding profile found`, which reaches the operator as a
worker crash wrapping an FFmpeg dump.

This constraint is specific to `decode: vaapi`. A software-decoded source uploads
through `format=<surface>,hwupload`, which converts the frame on the way to the
device, so a mixed-depth library transcodes to a single output depth — use
software decode when that is what you want.

##### Startup diagnostics

Every VAAPI preflight failure names the PCI address and has one operator action:

| Diagnostic | What to do |
|---|---|
| `VAAPI device must be a PCI address like 0000:f4:00.0` | Replace a node path or ordinal with the lowercase `lspci -D` address. |
| `PCI address ... has no VAAPI render node: ... does not exist` | Confirm the address with `lspci -D` and that a DRM driver bound the device. |
| `VAAPI render node is absent for PCI address ...` | The device was removed or its driver unbound; re-check `lspci -D`. |
| `... is not a character device` | Something other than a DRM render node occupies that path. |
| `permission denied opening VAAPI render node ...` | Add the worker's user to `render` (or `video` on hosts that own the node that way). |
| `... reports PCI address X but configuration names Y` | The `by-path` symlink is stale: `udevadm trigger`, or correct the configured address. |
| `the loaded VA driver build cannot encode hevc_vaapi ...` | Install a driver build carrying HEVC encode — on Fedora, `mesa-va-drivers-freeworld`. |
| `hevc_vaapi probe encode ... failed: <ffmpeg error>` | Read FFmpeg's own message; the driver has HEVC but the encode did not run. |
| `VAAPI capacity probe for N concurrent ... failed` | VAAPI exposes no session enumeration, so the cause cannot be attributed: lower `--vaapi-max-sessions` or retry when the device is idle. |
| `VAAPI readiness deadline of 300 seconds expired before <stage>` | A probe hung; the named stage is where. Check for a wedged FFmpeg process on the node. |

One VAAPI startup diagnostic is **not** a failure — the worker still binds and
becomes ready:

| Diagnostic | What to do |
|---|---|
| `VAAPI decode probe on PCI address ... did not prove <codec>: <reason>` | That codec was not proven on this driver build, so it is not advertised and sources in it will not be hardware-decoded — they still transcode with software decode. Expected on a build lacking the codec; if you expect it, read the quoted FFmpeg reason and check the driver build. |

This is the signal to watch after a host driver change. ADR 0052 §2 probes on every
start precisely because a driver swap moves capability with no VOOM configuration
change, and a codec that stops proving otherwise shows up only as candidates
disappearing.

VideoToolbox and NVIDIA workers print the same line through the same reporter, naming
their own device identity (see the NVIDIA and VideoToolbox sections).

##### Real-device acceptance

```
scripts/accept-vaapi-video-acceleration.sh 0000:f4:00.0
```

Per device, this binds a worker and asserts the readiness line names the
configured address, then runs three real `compliance execute` pipelines on that
device — 8-bit `nv12`/Main, 10-bit `p010`/Main10, and a VAAPI-decoded source —
reading each produced file back with ffprobe. It then plans the same policy over
each produced artifact in a database that never saw the source and requires the
planner to want nothing, and checks that no software encoder appears in any argv
the worker executed. It prints one `PASS`/`FAIL` line per check, exits non-zero
on any failure, and leaves its evidence directory in place. It is not part of
`just ci`: it needs the hardware.

#### Apple VideoToolbox encoding

On Apple silicon macOS, declare a host-scoped VideoToolbox worker on the owner
agent using its probed descriptor and an explicit session capacity.

The session declaration must be in `1..=16` and defaults to one. Startup
requires FFmpeg's `videotoolbox` accelerator, `h264_videotoolbox` and
`hevc_videotoolbox` encoders, and `scale_vt`. It executes H.264, HEVC, and AV1
decode pipelines for the supported eight- and ten-bit formats, then proves
every declared homogeneous concurrency group with first-frame and all-live
evidence. Inventory text alone never establishes readiness.

The supervisor and worker independently hash the normalized
`IOPlatformUUID`. Only the lowercase SHA-256 resource ID and
`videotoolbox:<resource-id>` token are persisted or logged. Raw platform UUID,
serial number, hardware UUID, and user name are not part of the contract.

Run host acceptance with an optional declared capacity:

```
scripts/accept-videotoolbox-video-acceleration.sh 4
```

The acceptance command checks real hardware pipelines, the run-local
readiness/retirement stdout contract, the durable host claim, descriptor
capabilities, identity non-disclosure, and clean claim removal.

VideoToolbox profiles use `bitrate_kbps`, the `default` preset, and an accepted
profile/pixel-format pair. `decode: video_toolbox` is explicit; no failure path
falls back to software encode or decode. Hardware decode rejects source/output
bit-depth mismatches and uses `scale_vt` only when downscaling.

On the same boot, claim recovery is conservative: any process at the recorded
PID, any member of the recorded process group, or any inspection failure
preserves the claim for manual investigation. A different boot session proves
the old processes are gone. The supervisor never signals an ambiguous macOS
process group.

Common startup failures include an Intel Mac or non-macOS host, a missing or
incompatible FFmpeg/FFprobe binary, a failed encoder/decoder/format pipeline,
an unprovable declared capacity, a supervisor/worker resource mismatch, or an
existing claim whose prior owner cannot be proven absent. Each fails before
readiness.

One VideoToolbox startup diagnostic is **not** a failure: the worker still binds and
prints this line on stderr before `BOUND`.

| Diagnostic | What to do |
|---|---|
| `VideoToolbox decode probe on resource ... did not prove <codec>: <reason>` | That codec path was not proven on this macOS build, so it is not advertised and sources in it will not be hardware-decoded. Read the quoted FFmpeg reason and re-check after a macOS update. |

The owner agent starts scan, hash, probe, transform and verification workers as
out-of-process children. Wait for its ready workers and effectively available roots
before scanning or executing. For a one-second software-only proof:

```sh
python3 scripts/acceptance-bootstrap.py smoke --workdir /var/tmp/voom-smoke
```

It must publish one observation and one policy member, then stop the API and agent
and remove the temporary credential. Hardware scripts use the same owner bootstrap;
VideoToolbox keeps claim/crash/retirement checks in a separate database.

### 3. Scan the library

For a large first import, start with metadata. Back up an existing database
and deploy matching binaries before applying migrations with `voom init`.
Direct verification uses migration
0066 (physical 26) and durable requests use 0067 (physical 27). Migration
0068 (physical 28) records a publishing session reference for verification timestamps.
Follow the [release procedure](../release-process.md) to
stop ticket creation, drain unfinished media work and finish or cancel scans
before switching versions in either direction. Deploy protocol 24 on the
CLI, API, agents, workers and custom quality scorers together. Restore the
backup and prior binaries for rollback. Re-inventory legacy roots.

```
voom scan --root <storage-root-id> --inventory-only
voom inventory list --root <storage-root-id> --limit 100
voom inventory verify --id <inventory-entry-id>
voom inventory status --request-id <request-id>
voom scan-session show --id <scan-session-id>
```

Inventory reads directory and file metadata. It lists primary files as batches
commit. Use `--no-wait` to return immediately and browse during the walk.
Pass the list envelope's `next_cursor` to `--after-id` for another page.
An inventory entry ID identifies a path under a root. A null `verified_at` means
the inventory has no current verification for that entry. A timestamp records
the last proof. Matching metadata alone cannot establish unchanged content.

Once the owner has walked the selected paths, it sends the sidecar groups.
A successful inventory saves a group for each primary, including those
without sidecars. A later inventory may reassign a sidecar, for example
when it finds a closer match in the same folder. An interrupted walk
keeps accepted sightings and publishes no new groups. Buffered sightings
can be lost. If the lease expires or the walk fails, inspect the session,
resolve the cause and request another inventory when the root is idle.

Select one live entry with `inventory verify`, even during a walk. Save
`request_id` and inspect `data.status` with `inventory status`. A second
selection of the same primary and inventory on that root shares outstanding
work. After a terminal result, selecting again requests fresh evidence.

- `waiting` means no admission yet. A running inventory must finish before
  its groups can be used. A full walk can invalidate the selected group.
  `expected_inventory_id` is only the expected revision.
- `admitted` and `running` identify the active `scan_session_id` and
  `ticket_id`. For verification, `membership_session_id` identifies the
  completed inventory used. Check `observation_count` and the scan session
  for progress. A published observation can precede terminal success.
- `retry` retains the prior IDs. An interrupted verification can be
  admitted once more before publication. Check `attempts` and `reason`.
  The API runs recovery at startup and periodically. Restart it to
  resume waiting work and recover expired attempts.
- `blocked` can indicate a failed walk or unavailable root. Fix the
  cause, inventory the root again and select the current entry. Do the
  same for `superseded` when the saved group is no longer current.
- `succeeded`, `failed` and `cancelled` end the request. Use
  `voom inventory cancel --request-id <request-id>` to stop a waiting
  or active request. Cancellation affects the shared request. Failure
  and cancellation retain evidence already accepted.

A traversal requested during verification gets the next slot before
waiting files. Use `scan --no-wait` to obtain its request ID immediately.
The default scan waits through admission and completion. A second walk
on a root with an active or queued walk still conflicts.

The owner checks access and metadata for
the named movie and its saved sidecars before hashing and after probing.
Verification never enumerates the tree. A newly added, closer match stays
undiscovered until another inventory. A fresh request reads the group again.

Check the session for success. For a missing ID, list the root again. For
a stale entry or changed group, check access and root settings, run a complete
inventory and select the listed entry again. A later inventory attempt, even
an interrupted one, or a later full sighting of that path requires a fresh
inventory. No background sweep starts on its own.

Listing and selection check current membership, including any saved
assignment, and the owner and ticket links. Even a failed verification
can leave an assignment. If current records disagree, selection can
return a database error before a request enters the queue. Preserve
the database and inspect scan history. Do not edit timestamps or
session references by hand.

Listing and selection check the direct publishing batch, evidence and
linked ticket. A full publisher linked to a request needs its single
lease, even after release. A contradiction can produce a database error
even after verification clears. Valid older catalogs can lack an index
entry, pin or request. These checks read only the catalog.
A selected verification must match the inventory group eligible at
admission. A later inventory can replace that group. Earlier sightings
of the same movie between that inventory and admission must be valid
repeat selections, each with one saved observation and its own ticket
and lease. A failed inventory can displace the original group even if
it never reached that movie.

Listing and selection also check intervening walks through the last
sighting, even after verification clears. A completed inventory omission
clears proof. An unread path in a full walk can retain it. An intervening
verification that accepted progress must have its one marked target,
even when listing a different movie. Inventory omissions require
batches published at acceptance. Contradictory
walks, accepted batches or verification history return a database error
before selection writes a request or event. An expired scan that still
holds the root despite a later scan on that root also stops expiry.
Preserve the catalog for diagnosis.

An unchanged relist can retain an earlier hold. A changed sidecar group
repeats the lookup. The first inventory can leave a legacy file unheld
when its size agrees. Even a verification of another movie can show that
a held file arrived too late or would have needed more moves than the
catalog records. Listing and selection check each active entry separately.
A contradiction in that entry's lookup or movement history returns a
database error. These checks cannot establish whether one location could
have served several entries at the same completion. Preserve the scan
and location history along with the affected entries when investigating.
For a retirement at the original path, preserve the full walk, its
completion time and count, its observations and the earlier start
watermarks. A walk cannot retire its observed primary or named
sidecar. Preserve sidecar evidence for the entire walk. One missing
locator can prevent retirement even at unrelated paths.
Two files cannot retire at one address in the same walk.
Even across scans, an exact start may show the next retiree already
occupied that address before the previous retirement. A later arrival
or a spare rename can still explain a replacement. Contradictory
retirements stop both listing and selection with a database error.

A readable omission marks a movie missing and records the live file
at that point, if present. Later omissions leave this hold alone.
A full walk retires unprotected files within its start watermark before
the lookup. Preserve the walk’s named sidecars and the history of any
protecting primary, including its retirement. An unread path keeps the
previous discovery and verification.

If an unchanged relist loses verification, check whether a readable
omission could explain the new lookup. The file may have needed a move
into the path after that walk. A subsequent departure and return would
then need two more moves. Keep intervening starts, competing retirements
and evidence of independent changes to the file or its group.
A full sighting can carry a hold after the original file moved.
For a retirement, preserve the final root and path, even without an
inventory entry there. Keep the retiring walk’s observations, named
sidecars, completion time, count and start watermark. Include earlier
starts on that root, even interrupted scans and verifications. A
higher earlier watermark can show that an unmoved replacement already
occupied the destination. Preserve movement history and later retirements
there. A replacement that moved in afterward can be valid.

#### Check verification coverage

```
voom inventory coverage --root 7
voom inventory list --root 7 --state pending --path 'Films/' --limit 20
voom inventory list --root 7 --state retry
```

Run these after the inventory above, using your own root ID.
Each command reads one catalog snapshot. Neither starts verification. The
reporting phase of ADR 0193 keeps verification explicit. Issue #1463
tracks scheduling and root limits.

- `verified` includes full-scan evidence. A later inventory retains
  verification only while sightings and membership agree. Check
  `oldest_verification_age_seconds` and per-entry `verification_age_seconds`.
  Ages are whole seconds, zero for future timestamps and null if unknown.
- `pending` selects current groups lacking verification, including active
  work. `missing`, `stale` (changed root epoch) and `ungrouped` (other
  entries without current membership) explain exclusions. States can
  overlap. `active` counts admitted and running requests. A latest `request` status such as `failed`, `retry` or
  `cancelled` can coexist with older verification. Check `attempts`,
  `reason` and, after interruption, `retry_reason` on that request.
- `pending_bytes` sums per-entry `logical_bytes` for unverified current
  groups and queued refreshes or retries once each, excluding active
  reads. One attempt estimates three primary lengths (hash plus two
  probe rechecks) and one length per sidecar. Values above the unsigned
  64-bit range are decimal strings. Actual hash, tool and network bytes
  are null when unmeasured. Additional tool reads and file growth can
  change actual use. This estimate cannot predict SMB traffic.

Filter by a literal case-sensitive path substring and one state or
request status. Repeat both filters with `--after-id` set to
`next_cursor` until that field disappears. Each page can see newer
data. If the catalog contradicts a publication or membership record,
preserve the catalog and logs for diagnosis. Avoid editing timestamps
or session references by hand.

To exercise this flow on Linux with FFmpeg, FFprobe and the local debug
binaries, run `python3 scripts/inventory-membership.py`. It generates 5,463
primaries under the checkout's test temp root. Linux access watches count
unique paths, with no measurement of read volume or SMB traffic. Local
elapsed times cover coverage and a complete pending listing with no
observed directory or payload reads, the inventory and full scan commands
and the first verification request through observed session success.
The fixture also changes interior bytes while restoring the original
mtime and checks that explicit verification publishes a different hash.

Inventory withholds changed and missing addresses from new policy inputs until verified again. To verify
the whole root, refresh snapshots and reconcile missing locations, run a
full scan. This can read the entire library several times.

```
voom scan --root <storage-root-id>
```

Requests a durable scan run and polls it to a terminal state (`--no-wait`
exits after the request). The bytes are read by the storage-owner node's
agent, so that node's config must declare `scan_library`, `hash_file`, and
`probe_file` workers (see `operator-node-agent.md`). Non-media files
(unsupported extensions) are excluded at discovery. Folders with the
name `.voom-held`, in capital or small letters, are reserved for VOOM and are not scanned. Files in
such a folder that VOOM knew before are marked as absent by the next successful scan.

To keep other folders out, such as snapshots and trash on a network share, give the root exclude
patterns ([ADR 0190](../adr/0190-apply-include-and-exclude-patterns.md)):

```
voom library root update --root-id <storage-root-id> --exclude-glob '@Recently-Snapshot' --exclude-glob '.Trash-*'
```

`*` stands for any part of a name, `?` for one character, and `**` for any number of folders. A pattern
without `/` matches a name at any depth, another one the path from the root, such as
`movies/*/extras`. `--include-glob` scans only the main files that match or that are in a folder that
matches. Exclude patterns win. An update replaces all patterns of its kind; `--clear-include-globs` and
`--clear-exclude-globs` remove them. The next successful full scan marks known files that the patterns
leave out as absent, so VOOM no longer converts them. It does not change the files themselves.

Patterns apply also to the files that VOOM makes in this root, so do not leave out converted files. With
only `--include-glob '*.avi'`, or with `--exclude-glob '*.mkv'`, a converted `.mkv` file is not seen:

- If its original is still there, a later run converts the original again.
- If it replaced its original, the film is no longer in the library. The converted file stays on disk,
  but the held original is still deleted when its holding time is over.

`--extension` has the same effect if its list lacks the extension of the converted files.

To get a replaced original back, run `voom original undo` before you change the patterns. It works while
the converted file is left out. If the patterns let the converted file in again, the next scan adds it as
a new file. `voom original undo` is then refused until you move that file away and scan again.

Update the node agents before you use patterns: an older agent ignores them and scans everything.

Files become usable while the scan runs: each accepted batch publishes its files
at once ([ADR 0144](../adr/0144-batch-time-scan-publication.md)). Section 5 shows
how to select one file. Publishing starts no work by itself.

Only a successful full scan reconciles verified locations. It marks unseen files of that
root as absent. A failed, cancelled or stale scan keeps what it published, marks
nothing as absent, and can leave the root partly refreshed. `voom scan` and
`voom scan-session cancel` print a warning that says so. `observation_count`
counts the files the scan reported, not the files it published. Before you treat
an input set as the whole library, check that the latest scan of every root in it
succeeded.

Run the same command again to refresh provider facts, such as cover-art metadata,
for files ingested by an older probe worker. A rescan covers the selected root;
there is no file-selection flag. Each accepted batch appends a snapshot for each
primary with agreed probe evidence, including unchanged files. Unchanged content
keeps its file-version identity. Files without usable probe evidence retain their
previous snapshots.

A file whose content changed since the last scan, because you replaced or edited it, becomes a new
file for VOOM. The history of the old one stays, but a lock on it does not hold for the new one. If
VOOM is delivering a result of the old file or moving or deleting files for it at this moment, the
control plane logs `the file changed while it is in use`. Scan again when that is done. It logs the
same for a converted file whose original is still held. That file keeps its old record until the
original is put back or deleted, so runs over it fail. A changed file without usable probe evidence
keeps its old record as well.

A run over an input set that was made before the change does not take the new file. The step for the
old file fails with `is gone or has changed since this input set was made`, and the run goes on with
the other files if the policy says `on_error: continue`. If the policy has nothing to do for the old
file, the run does not report the change. Make a new input set to work on the new file.

If you renamed the old file to make room for the new one, the old file keeps its record under its new
name. Once a scan has recorded the new file, runs over the older input set work on the old one under
its new name. This needs inode numbers that stay the same when a file is renamed. It does not work
for a file that VOOM wrote, such as a converted file: that one becomes a new file.

If you delete, edit, move or rename a converted file while its original is still in the library, the
end of the next successful scan goes back to the newest earlier version that is still there, and a
new run works on that one. This is the original, or a result of an earlier run or phase, also one
that is still in staging. An edited file needs usable probe evidence for this, as described above.
A converted file that is still in the library becomes a new file of its own, and the new result gets
another name if that one is taken. This waits for a later scan while a job still works on the file.
An interrupted job that is still `open` counts too, until you resume it or end it with
`voom job cancel`. So does a delivery that needs recovery, until it is recovered, and a check of the
converted file that you asked for and that no node has run yet.

A scan that cannot read a folder or a file leaves what it knows in there as it is, and scans the
rest. The log of the node agent names what it could not list after `the scan could not read these
files and folders`, and each file whose content it could not use after `the scan got no usable facts
from this file`. The scan fails, and marks nothing as gone, if it cannot read the top folder of the
storage root, if that folder went away or came to lead to other storage during the scan, or if there
are too many such paths to list. Until a scan can read a folder that the log names, it also does not
notice files that you delete or move in there. Correct the permissions, or remove the unreadable
entries.

A folder where storage is not mounted is empty, and a scan takes the files in it as gone. Check that
the whole storage is there before you scan. Otherwise new runs can convert files again whose
converted files are on it.

Historical snapshots and stored input-set references remain intact. Newly
generated plans use the current active snapshot, including when generated from an
existing input set; already planned operations retain their explicit snapshot
pins. To capture a new root-scoped input set after rescanning, use a fresh slug:

```sh
voom policy input create-from-scan --root <storage-root-id> --slug library-refreshed
```

Capture its `input_set_id` for planning. Repeated scans retain observation history,
even when normalized facts are unchanged. See [ADR 0131](../adr/0131-explicit-media-snapshot-refresh.md).

### 4. Author and accept the policy

```
voom policy create \
  --slug remux-to-mkv-and-transcode-to-hevc \
  --file remux-and-hevc.voom
```

Capture `version_id` from the envelope (this is the accepted version). The slug
must match the policy identity compiled from the document; for the sample policy,
that slug is `remux-to-mkv-and-transcode-to-hevc`. The sample policy
(`crates/voom-control-plane/tests/fixtures/policies/remux-and-hevc.voom`):

```
policy "remux to mkv and transcode to hevc" {
  phase remux {
    container mkv
  }
  phase transcode {
    depends_on: [remux]
    transcode video to hevc
  }
}
```

Two phases, applied as barriers across files (ADR-0007): every file is remuxed in
the remux phase, then every file is transcoded in the transcode phase, with the
transcode operating on the remuxed output. Files already compliant for a phase are
skipped.

**`policy create` is not idempotent** — `policy_documents.slug` is `UNIQUE`. On a
re-run, either `voom policy list` to find the existing document id and
`voom policy version add --document-id <id> --file <f>`, or choose a new slug.

#### Interlaced video

DVDs, older broadcasts and some camera files are interlaced. To make them progressive, add
`deinterlace: auto` to the video settings, or `--deinterlace auto` to `voom profile create`:

```
transcode video to hevc {
  encoder: libx265
  preset: medium
  crf: 20
  deinterlace: auto
}
```

- Only files marked interlaced are treated, also when their codec already matches. All others are
  handled as without the setting. The frame rate stays the same.
- A file that was scanned before this version is blocked with "rescan this file".
- Interlaced video that is not 4:2:0 is blocked.
- It does not work with `decode: vaapi` or `decode: video_toolbox`; use `decode: software`. NVIDIA
  decoding works, but VOOM does not decode MPEG-2 with it, and many interlaced files are MPEG-2.
  `decode: software` handles all of them.
- A worker whose FFmpeg has no `bwdif` filter prints `ffmpeg does not list the bwdif filter` when it
  starts, and refuses these jobs. No such line means the filter is there.
- The mark can be wrong. An interlaced file marked progressive is not treated. In MPEG-2, H.264 and
  other older codecs each frame has its own mark, and unmarked frames stay as they are. In HEVC, AV1,
  VP8 and VP9 files the filter runs over every frame when the file is marked interlaced. Film transferred to
  29.97 frames per second becomes watchable, but not smooth. The next section is for such files.

See [ADR 0169](../adr/0169-deinterlace-files-marked-interlaced.md).

#### Film stored with 29.97 frames per second

Films and many older series were shot with 24 pictures per second. For American television and DVDs
these were spread over 29.97 interlaced frames. `deinterlace: film`, or `--deinterlace film`, puts the
pictures together again. The result has 23.976 frames per second, the same length, and no comb lines:

```
transcode video to hevc { goal: balanced  deinterlace: film }
```

Use it for a folder that you know was shot on film. VOOM does not choose it by itself, and it does not
replace `auto`:

- Before each encode, the worker looks at twelve pieces of 5 seconds. The original stays when fewer
  than three quarters of the moving parts repeat a frame as film does, or when too little moves to
  tell. The result says "the video is not clearly film" with the numbers. Later runs leave the file
  alone unless you add `--retest`.
- The worker looks at every video with 29.97 frames per second that needs an encode, because the
  interlaced mark of such files is often wrong. A file that already meets the profile (codec,
  container, size, pixel format, codec profile and level) and is not marked interlaced counts as done,
  so nothing looks at it.
- The rate is the average that ffprobe states for the video. For an MP4 file with parts stored at 24
  frames per second it can be lower. The file then counts as one with another frame rate.
- Film whose bottom field comes first is recognized only if the file is marked that way. Otherwise the
  original stays as "not clearly film".
- An interlaced file with another frame rate is skipped, and the plan says why. A progressive file with
  another frame rate is handled as without the setting.
- Only 8-bit 4:2:0 video works. The result can still have 10 bits (`pixel_format: yuv420p10le`).
- Parts that were recorded on videotape, such as the titles of some series, lose one frame of five and
  move less smoothly. A file that is mostly videotape keeps its original.
- Scores, the check before an original is replaced, and the pictures of the quality report compare the
  new file with the rebuilt original.
- A picture can start up to 21 ms earlier or later than in the original.
- The decoders are limited as for `auto`. A worker whose FFmpeg lacks one of the filters `bwdif`,
  `decimate`, `fieldmatch`, `fps`, `setpts` or `signalstats` refuses the jobs and names the filter.

See [ADR 0191](../adr/0191-rebuild-film-pictures.md).

To find videos in a library that show film at a video frame rate, run the survey script. It needs only
Python and FFmpeg, not VOOM, and it only reads the videos:

```
python3 scripts/film-judder.py /path/to/library --out /path/to/report
```

`report.csv` has a verdict for each video with about 30 or 60 frames per second, and lists the files that
could not be read. `repeated` is film with repeated pictures, and `interlaced` is a video whose frames
still have comb lines. MPEG-2 files are only tested with `--mpeg2`. A second run with the same report
folder tests only new and changed files, and those that could not be read. `--help` explains all
verdicts and what is left out. A verdict is a hint: look at a few pictures before you act on it.

#### Encoder settings

These settings mean the same on every encoder that has them. They go next to `preset` and `crf`, or
as options such as `--keyframe-seconds 5` to `voom profile create`. Leave a setting out to let the
encoder choose.

```
transcode video to hevc {
  encoder: libx265
  preset: medium
  crf: 20
  keyframe_seconds: 5
  maxrate_kbps: 12000
  bufsize_kbps: 24000
}
```

| Setting | Meaning | Encoders |
|---|---|---|
| `lookahead_frames` | How many frames the encoder looks ahead. More is slower. | `libx265` 10–250, `hevc_nvenc` 10–27, `libaom-av1` 10–48 |
| `b_frames` | Most B-frames in a row. | `libx265` 0–8, `hevc_nvenc` 0–4 |
| `keyframe_seconds` | Longest distance between keyframes, 1–60. Shorter makes seeking faster and files larger. | `libx265`, `libsvtav1`, `libaom-av1`, `hevc_nvenc` |
| `maxrate_kbps` | Ceiling of the average bit rate, 100–100000. | `libx265`, `libsvtav1`, `hevc_nvenc` |
| `bufsize_kbps` | The buffer over which the ceiling is measured, half to ten times the ceiling. Always set it together with `maxrate_kbps`. | `libx265` only; the others choose the buffer themselves |
| `adaptive_quantization` | Moves bits to where the eye notices them: `off`, `spatial` (within a picture), `temporal` (between pictures) or `both`. | `hevc_nvenc` all, `libx265` only `off` and `spatial` |
| `adaptive_quantization_strength` | 1–15; 8 is the encoder's default. Needs `spatial` or `both`. | `libx265`, `hevc_nvenc` |

- A setting that the encoder does not have, or a value outside its limits, is refused when the policy
  is uploaded. VAAPI and VideoToolbox have none of these settings yet.
- With `libx265` and the preset `ultrafast`, five or more `b_frames` also need `lookahead_frames`. Tune
  `zerolatency` takes no `b_frames`, and it takes `lookahead_frames` only with a ceiling. So does tune
  `grain` with a preset faster than `medium` or with `b_frames: 0`.
- On `hevc_nvenc`, tune `uhq` chooses lookahead, B-frames and adaptive quantization itself, and tune
  `lossless` has no ceiling and no adaptive quantization.
- `keyframe_seconds` needs the frame rate. A file whose scan found none is blocked.
- The ceiling is an average, so single seconds can be higher. `hevc_nvenc` can go two to
  three times above it in the first second of a file.
- Without `maxrate_kbps` and `codec_level`, VOOM gives `hevc_nvenc` a ceiling of 30 Mbit/s for
  pictures up to 2048x1088 pixels in total, 100 Mbit/s up to 4096x2176 and 240 Mbit/s for larger ones. Above about
  128 frames per second 1080p gets 100 and 4K gets 240. Otherwise NVENC picks a
  ceiling itself, 12 Mbit/s for 1080p film, and a lower `cq` changes nothing there
  ([ADR 0180](../adr/0180-nvenc-gets-a-stated-bitrate-limit.md)). With `codec_level` alone, the
  limit of that level applies. Earlier versions gave no ceiling, so they can have kept originals whose
  quality target was out of reach; a run with `--retest` tries them again.
- With `codec_level`, a ceiling or buffer above the limit of that level is refused. For level 4.0 that
  is 30000 on `libx265` and 12000 on `hevc_nvenc`.
- A new setting does not convert files again that already count as done.

See [ADR 0170](../adr/0170-encoder-settings-with-one-meaning.md).

#### Size limit

`max_size_percent` keeps the original when the new file is not small enough:

```
transcode video to hevc {
  encoder: libx265
  preset: medium
  crf: 20
  max_size_percent: 80
}
```

- The size of the whole new file is compared with the file it replaces. Above 80 percent the new
  file is deleted and the original stays. Exactly 80 percent is accepted.
- The value is a whole number from 1 to 1000. `none` means no limit, the same as leaving it out.
- The size is known only when the file is finished, so a kept original takes as long as a
  converted one. Later runs do not try it again; see "Output, re-runs, and partial failure".
- Only a policy with its video settings inline can have a limit. Stored profiles have none.
- Leave the limit out when size is not the reason for the conversion, such as for a device that
  plays only HEVC.

See [ADR 0175](../adr/0175-size-limit-for-converted-files.md).

#### Quality goals

A goal is the shortest way to ask for a quality. It is the recommended start:

```
transcode video to hevc { goal: balanced }
```

| Goal | Average score | Worst scenes | Size limit | Use |
|---|---|---|---|---|
| `archive` | 96 | 92 | 90 % | closest to the original |
| `balanced` | 94 | 88 | 80 % | for most libraries |
| `compact` | 91 | 84 | 70 % | smaller files, small losses |

- Scores are VMAF scores; "Quality target" explains them, the search and the check. A goal also
  stands for `deinterlace: auto` and `on_conflict: keep_original`. It works for `hevc` only.
  "Interlaced video" says which files must be scanned again first.
- A setting beside the goal replaces that part, for example `goal: balanced  max_size_percent: 60`.
  A `quality_target` beside it replaces both scores.
- Without `encoder`, VOOM uses the GPU (`hevc_nvenc`, preset `p5`) for each file whose node has an
  NVIDIA worker that has proven it for the file's bit depth and the score. Otherwise, and for
  pictures smaller than 130x34 or larger than 8192x8192, it uses `libx265` with preset `medium`. The
  plan shows the choice and the reason. A node that has only a GPU worker cannot take files the GPU
  does not support; they fail with a message.
- A GPU worker that is offline still counts, and the files wait for it. To use the processor instead,
  cancel the job, remove the GPU worker from the agent's configuration, restart the agent and start
  the run again. Files that a running job already planned for the GPU keep waiting for it.
- `preset`, `tune`, `decode`, `maxrate_kbps`, `bufsize_kbps` and `encoder_options` need `encoder`
  beside the goal. With `decode: vaapi`, state `deinterlace: off` too. VideoToolbox
  cannot be used with a goal.
- A file whose original was kept is not tried again for the same goal, also when a GPU was added or
  removed since.

See [ADR 0177](../adr/0177-goals-and-gpu-first.md).

#### Quality target

With `quality_target` you state the wanted quality, and VOOM finds the encoder setting for each file:

```
transcode video to hevc {
  encoder: hevc_nvenc
  preset: p5
  quality_target { metric: vmaf  average: 94  worst_scenes: 88 }
  max_size_percent: 80
  on_conflict: keep_original
}
```

| Setting | Meaning | Default |
|---|---|---|
| `metric` | `vmaf`, from 1 to 100, or `xpsnr`, from 1 to 60 decibels | `vmaf` |
| `average` | the average score of all frames | required |
| `worst_scenes` | 95 percent of all 4-second scenes must reach this score | not checked |
| `max_size_percent` | see "Size limit" | `100` with a target |
| `on_conflict` | what to do when target and size limit exclude each other | `keep_original` |

- Scores are whole numbers.
- A target replaces `crf`, `cq`, `qp` and `bitrate_kbps`. It works with every encoder but
  VideoToolbox, and only in a policy with its video settings inline.
- VOOM encodes samples with up to eight settings, encodes the whole file with the best one, then
  scores every frame. A result that is more than 0.5 below the average, or whose worst scenes miss
  their score, is encoded once more. If the second one misses too, or is over the size limit, the
  results of both can lead to a third and last encode. If none fits, the original stays. `favor_size` uses the result of the first encode even if it misses. For one hour of 1080p video, the search
  took 3 to 6 minutes and the check 13 minutes on the test machine.
- `keep_original` keeps the original when target and size limit cannot both be met. `favor_quality`
  ignores the size limit. `favor_size` takes the best quality that fits the size limit, also below
  the target.
- `voom file explain` shows under `quality` each setting tried, its score and the scores of the
  finished file. Of the many similar commands for the samples it shows one encode and one score for
  each setting; `details` has the positions of the others.
- VMAF needs an FFmpeg built with `libvmaf`, XPSNR needs FFmpeg 7.1 or newer. A worker tests both when
  it starts. If no worker on the file's node has the metric, the file fails and the message names it.
- A video fails when its size, pixel format, stated colour standard, brightness range (limited or
  full) or rotation changes partway: part of it would lose detail or be shown wrongly, without a
  lower score. It may start without a stated colour standard and state one later, except the wide
  colours of most HDR video. The new file then states none either, except when only its first few
  pictures lack them: it can then state them for the whole video. When a video fails, the original
  stays. The failure can come only after the whole video was encoded. An H.264 file whose rotation is stated in its video
  stream can also fail when the rotation stays the same. FFmpeg does not
  report a change of only the primaries or the transfer function. Version 6.1 reports no change of
  colours or range.
- While a job runs, its samples and encodes are in a folder `voom-quality-…` in the staging folder.
  Plan space there for one more copy of each file being converted. If a worker or the node agent is
  killed, the agent removes the folder when the step ends or at its next start.
- With several jobs at once (`max_parallel_jobs`), each one uses its share of the processors for
  scoring.

See [ADR 0176](../adr/0176-find-the-setting-for-a-wanted-quality.md).

#### Minimum quality

A goal is what the encoder aims for, measured on short samples. `score video` compares the whole
finished file with its original and says when it is worse than you accept:

```text
phase quality {
  depends_on: [verify]
  score video {
    require vmaf.average >= 93
    require vmaf.worst_scenes >= 88
    require banding.added <= 2
    record xpsnr
    on_low: review
  }
}
```

- `require` sets a limit for a measure. `record` stores the scores of a scorer without a limit. Each
  stands on a line of its own. The scorers and their measures are described in
  [Score the picture of a converted file](#score-the-picture-of-a-converted-file).
- `on_low: review` is the default: a file that did not pass does not replace its original until you
  [accept it](#decide-about-a-file-with-low-quality). `on_low: report` only names the file.
- The step needs a phase of its own, and no later phase can change the file.
- It scores files that were converted from an original which is still there, also by an earlier run.
  A file that has a result is not scored again. If a scorer failed, repeat it with
  `voom quality score`. If you change a limit, scored files keep the old one; use
  `voom quality list --require` to see what the new one means for them.
- Bad scores never make a run fail.
- If no worker of the node has a scorer of the policy, the file is blocked before its first change. If
  the worker is only offline, the run waits for it. `voom job cancel` ends the wait.
- If a scorer is removed during a run, no further file is encoded. A file that the run has encoded
  already is finished and counts as `not_scored`. A file from an earlier run is blocked until the
  scorer is there.
- The newest check with limits decides about a file. A later policy without limits only records its
  scores, and does not end a review. The limits, scores and decision of a converted file also count for
  a file that is made from it, until that one is scored with limits.
- Video with a changing frame rate keeps every frame, because frames are compared by position.

Scoring reads the whole film once more. An episode takes about five minutes with all three scorers.

#### Encoder options

These are options of one encoder, under the encoder's own names. Both names and values are quoted:

```
transcode video to hevc {
  encoder: libx265
  preset: medium
  crf: 20
  encoder_options { "psy-rd": "1.5"  "deblock": "-1,-1" }
}
```

For a stored profile, repeat `--encoder-option psy-rd=1.5` in `voom profile create`.

| Encoder | On or off, `1` or `0` | Other values |
|---|---|---|
| `libx265` | `amp`¹, `cutree`, `early-skip`, `limit-modes`¹, `rect`, `sao`, `ssim-rd`, `strong-intra-smoothing`, `tskip`, `weightp` | `b-adapt` 0–2, `cbqpoffs` and `crqpoffs` −12–12, `ctu` 32 or 64, `deblock` two numbers from −6 to 6, `max-merge` 1–5, `me` `dia` `hex` `umh` `star` `sea` `full`, `merange` 0–256, `nr-inter` and `nr-intra` 0–2000, `psy-rd` 0–5.0, `psy-rdoq`² 0–50, `qcomp` 0.5–0.9, `rd` 2–6, `rdoq-level` 0–2, `ref` 1–6, `rskip` 0–2, `scenecut` 0–100, `subme` 0–7, `tu-inter-depth` and `tu-intra-depth` 1–4 |
| `libsvtav1` | `enable-dlf`, `enable-qm`, `enable-variance-boost`, `film-grain-denoise`³ | `enable-tf` 0–2, `film-grain` 0–50, `hierarchical-levels` 2–5, `luminance-qp-bias` 0–100, `qm-min`⁴ 0–14 and `qm-max`⁴ 0–15, `scm` 0–2, `sharpness` −7–7, `tile-columns` 0–4, `tile-rows` 0–3, `variance-boost-strength`⁵ 1–4, `variance-octile`⁵ 1–8 |
| `libaom-av1` | `enable-cdef`, `enable-chroma-deltaq`, `enable-qm`, `quant-b-adapt` | `aq-mode` 0–3, `arnr-maxframes` 0–15, `denoise-noise-level` 0–50, `enable-keyframe-filtering` 0–2, `qm-min`⁴ 0–14 and `qm-max`⁴ 0–15, `sharpness` 0–7, `tile-columns` and `tile-rows` 0–4 |
| `hevc_nvenc` | `unidir_b` | `b_ref_mode` `disabled` `each` `middle`, `dpb_size` 1–16, `multipass` `disabled` `qres` `fullres`, `refs` 1–4 |

Needs also: ¹ `rect` 1; ² `rdoq-level` 1 or 2; ³ `film-grain` above 0; ⁴ `enable-qm` 1, and `qm-min`
not above `qm-max` (unless set they are 8 and 15 in `libsvtav1`, 5 and 9 in `libaom-av1`);
⁵ `enable-variance-boost` 1.

- Anything else is refused when the policy is uploaded, with the reason. That includes options that
  read or write files, and options that a setting above already controls.
- An option that does nothing with the other settings is refused too, such as `b-adapt` with
  `b_frames: 0`, `cutree` with tune `zerolatency`, or `b_ref_mode` with the NVENC preset `p1`.
- Before the first file, each worker encodes ten test frames with the same arguments. `voom file
  explain` shows that run as `settings_check`.
- When the encoder refuses or ignores an option, in the test or in the real encode, the file fails
  with the encoder's own message and nothing is converted. Example: `--tskip disabled, requires
  --rdlevel 3 or higher` means that `tskip` also needs `"rd": "3"`.

- The table holds for SVT-AV1 3.1. Version 2.3, which the container worker has, lacks `sharpness` and
  `luminance-qp-bias`. Version 4.3 does not use `scm` with a preset above 8. Files fail in these cases
  as described above.

See [ADR 0171](../adr/0171-encoder-options-from-a-tested-list.md).

#### Sample policy catalog

The two-phase policy above is the minimal example. A set of committed samples in
`crates/voom-control-plane/tests/fixtures/policies/` exercises the full V1(+V1.1)
vocabulary; each has a planner-oracle test in
`crates/voom-control-plane/tests/policy/sample_policies_plan.rs` pinning what it plans:

| Sample | What it does |
|--------|--------------|
| `container-normalize.voom` | Remux every file to mkv; already-mkv files are a no-op. |
| `language-cleanup.voom` | Keep only the preferred-language audio/subtitles, then order tracks, select the first retained audio as default, and preserve subtitle defaults. |
| `reference-user.voom` | The whole-library flagship: mkv + HEVC video + E-AC-3 5.1 audio + a synthesized stereo downmix + language-filtered keep + best audio/preserved subtitle defaults + `verify artifact`, run as a five-phase barrier chain. |
| `verify-heavy.voom` | An artifact verification between each mutating phase. |

For a real whole-library run, `reference-user.voom` is the closest to a
production policy. Both samples use `defaults audio best` and
`defaults subtitle preserve`, so several retained English audio tracks or no
forced subtitles do not cause an exact-one defaults-filter block. The flagship
ranks retained audio by its configured language preference (`eng`, then `und`),
then provider stream index; language-cleanup has no configured preference and
uses provider stream index. This does not classify commentary. Retained subtitle
default flags stay as supplied, including zero or multiple defaults. Explicit
`defaults ... where ...` filters still require exactly one retained match.
Final flagship real-media acceptance remains tracked by #339.

Its language filters
(`keep audio where language in ["eng", "und"]`,
`transcode audio to eac3 where language in ["eng", "und"]`) behave predictably on a messy
library (ADR 0021):

- **Untagged audio is treated as `und`.** A file whose audio carries no language
  tag matches the `und` clause instead of blocking; the plan carries a per-file
  `untagged_track_language_defaulted` warning so you can see which files were
  defaulted.
- **A no-matching-language file fails per file, never silently.** If a file's
  only audio is a language the policy does not keep, the language-filtered audio
  transcode is blocked for that one file and a remux that would strip its last
  audio track is rejected at execution (`no audio track survived the track
  filters`) — surfaced as a `terminal_failure` issue for that file while the rest
  of the library proceeds. voom never emits an audio-less artifact.

**A file that ends early fails per file.** If a source is shorter than its own container
says, for example after an interrupted copy, the first media step or `verify artifact`
fails that file with `MALFORMED_MEDIA` and this reason:

```text
media ends early: the Matroska container declares 4996863467 bytes but the file has 2106824423
```

Nothing is delivered for that file, and retrying it cannot help. Replace the source with a
complete copy and scan again. MPEG-TS files record no total length, so a cut one is not
detected. Neither is an AVI over 1 GiB or a fragmented MP4 cut exactly between two chunks.

**Recordings, discs and old files.** VOOM converts `.ts`, `.m2ts`, `.mpg`, `.mpeg` and `.avi` files
like the others, with these differences:

- `transcode audio` and `synthesize audio` refuse these files, because the picture times that they
  would copy are missing or jump. Put a phase with `container mkv` or `transcode video` first.
- `container mkv` refuses a `.mpg` or `.mpeg` file with several tracks of one kind: `mkvmerge` lists
  them in another order than the scan, so it could keep the wrong one. Use `transcode video` first.
- The uncompressed sound of Blu-ray and DVD (`pcm_bluray`, `pcm_dvd`) does not fit into MKV.
  `transcode video` writes FLAC, which keeps every sample and the speaker layout.
  `container mkv` keeps the samples as plain PCM, but loses which speaker each channel is for.
- FFmpeg cannot write teletext to MKV, so `transcode video` refuses the file with
  `track s:0 is teletext`. Put a phase with `container mkv` first: `mkvmerge` turns teletext into SRT.
  VOOM has no way yet for a file whose teletext has several subtitle pages: `mkvmerge` makes a track
  of each, so `container mkv` refuses it too. The same is true if no page holds subtitles.
- `transcode video` refuses a recording with two programs: it needs exactly one video track.

Ordinary `transcode audio to eac3` preserves source channels and metadata. Planning blocks
selected unsupported layouts, including 7.1/8 and 6.0/6, because FFmpeg would otherwise reduce
their channel counts. Missing channel/layout facts also block an encode; refresh the media
facts or choose a codec that can preserve the source. A true no-op does not need encoding.

For an intentional downmixed companion, the existing syntax is:

```voom
policy "EAC3 companion" {
  phase downmix {
    synthesize audio from channels > 6 { codec eac3 channels 6 }
  }
}
```

This adds a non-default six-channel EAC3 companion and retains the original multichannel
track. A later run does not add it again while the file has a track with this codec, this channel
count and the language and commentary role of the source (ADR
[0178](../adr/0178-added-audio-tracks-are-not-repeated.md)). If another step converts the added track,
add it in the codec of that step. Otherwise each run converts it and adds another.

The added track does not make a later unconditional EAC3 transcode of that original valid; keep
selection and final-policy requirements explicit. ADR [0130](../adr/0130-eac3-preserved-audio-contract.md)
records the preservation rule.

A file with no audio stream matching the `from` filter is skipped by this step and continues
to later phases.

### 5. Build an input set for the activated root

```
voom policy input create-from-scan --root <storage-root-id> --slug lib1
```

Builds one input set covering live **video** file-versions under this root; non-video /
unprobeable files are skipped (the envelope reports `included_count` /
`skipped_count`). Capture `input_set_id`. During a scan it covers only the files
published so far.

To select one published file, also while its scan is still running:

```
voom event list --kind file_location.rooted_recorded
voom event list --kind media_snapshot.recorded
voom policy input create-from-scan --slug one-file \
  --file-version-id <file_version_id> --media-snapshot-id <media_snapshot_id> \
  --container <container> --video-codec <codec>
```

In the first list, find the newest event whose `storage_root_id` and `provider_relative_locator`
match the file and take its `file_version_id`. A file that was hardlinked, renamed or moved is
listed under `file_location.rooted_aliased` or `file_location.rooted_recorded_by_move` instead. In
the second list, take the newest `media_snapshot_id` with that `file_version_id`. Both lists show the
newest events first; pass `next_cursor` to `--after-id` for older ones.

Give the container as VOOM names it, not as the longer format name that `ffprobe` prints: `mkv`,
`mp4`, `avi`, `ts` (also for `.m2ts`) or `mpg` (also for `.mpeg`). The planner compares this value
as text. Give the video codec as `ffprobe` names it, for example `h264`. Planning reads all other
facts, such as the picture size, from the scanned file.

Policy-input creation accepts at most 10,000 aggregate members and 32 MiB of
serialized draft data. An ordinary whole-scan input uses one member for its
fixture label, leaving room for 9,999 video snapshots. An over-budget request
fails with `POLICY_VALIDATION_ERROR` before any input-set rows are written.
Split a larger or fact-heavy library into root-scoped inputs:

```
voom policy input create-from-scan --root <library_root_id> --slug lib1-root1
```

### 6. Execute

```
voom compliance execute \
  --policy-version-id <version_id> \
  --input-set-id <input_set_id> \
  --max-in-flight-files 4 \
  --output-dir /path/to/output
```

There is no staging option here. Each library root's saved staging root decides
where its results are staged. The bootstrap helper sets it; to change it:

```
voom library root update --root-id <root_id> \
  --staging-root <staging_root_id> --output-root <output_root_id>
```

The staging root needs its own default output root too, and `--output-dir` must be
inside it. Delivery reads that default from the root the staged file is on:

```
voom library root update --root-id <staging_root_id> --output-root <output_root_id>
```

Without `--output-dir`, all results stay in staging, including intermediates. The
command logs a warning on stderr for the final result of each file that finished
without a blocked or failed phase; the JSON result does not list them. Results of
blocked or failed files stay in staging with or without `--output-dir`, and are not
logged. "Results" here are committed copies, under `.committed/`. The files the workers
wrote are removed separately; see "Worker output in staging" below.

## Output, re-runs, and partial failure

- **Only final artifacts land in `--output-dir`.** Each admitted file advances
  through its phases independently. Its terminal chain tip is promoted as soon
  as that file finishes, then superseded intermediates are removed from staging
  before the slot is refilled.
- **With `--output-dir`, the file window bounds staging residency.** `--max-in-flight-files` defaults
  to 4. Worker capacity still controls operation concurrency; this option limits
  how many file pipelines may retain staged artifacts at once.
- **Worker output in staging.** A worker writes each step's output to staging, and VOOM
  commits a copy of it under `.committed/`. The node agent removes the worker's original as
  soon as the copy is recorded, and the partial output of a step that fails. The failure
  reason, with the FFmpeg message, stays in the database. Empty folders stay. If a file
  cannot be removed, the run continues and the node agent logs `worker_output_kept`. Not
  removed:
  - the output of a step whose completion was rejected or interrupted, or whose lease was
    lost, because an unfinished commit may need it;
  - what a node agent was working on when it was killed or crashed.

  A retry of a video or remux step replaces its file; otherwise it stays. The file window does not
  limit these files, nor the results of failed files described above.
- **Add-only.** Promotion never overwrites. Source files are never modified. A converted file
  gets the title of its original, with the ending of its new container: `Film.mp4` becomes
  `Film.mkv`. If another file has that name in `--output-dir`, it becomes `Film.2.mkv`. This also
  happens when a later run converts the same file again into the same folder, and when
  `--output-dir` is the library folder itself. Extracted audio keeps the name of its step. If a file
  with that name already exists, the run fails. A file that has the name VOOM tries, has exactly the
  bytes of the result and is not recorded is taken as an interrupted delivery of it and used.
- **A real-library run can partially succeed** (some files committed, some
  failed). Read partial state with `voom compliance report --job-id <job_id>`.
  To resume, stop the prior executor and run the original `compliance execute`
  command with `--resume-job-id <prior_job_id>`. Keep the same accepted policy
  version, input set, file window, output directory, and safety policy option.
  Use the latest attempt's job ID from its success or partial-error data.
  Resume opens a new job and reconciles the recorded per-file phases: completed
  work and verification evidence are carried forward rather than repeated.
  A file that a failed step blocked is tried again, from the phase of that step. If the
  step fails again, the run ends with its error and exit code 2. With `on_error: continue`
  it finishes the other files first. Without it, it takes no further files. A file that
  the policy blocked stays `blocked` and does not make a run fail.
  A file is left out if one step of a phase made a new version of it, and another step of
  that phase failed or had not ended. The resume goes on with the other files and ends with
  "file … cannot be resumed" and exit code 2. The new version stays in staging and is not
  delivered. To avoid this, give each step that changes the file its own phase. If a scan finds that
  version gone, the next resume does the phase again.
  A file is also left out if a scan went back to an earlier version because its converted file is
  gone or has changed. Each later resume leaves it out too, also if the converted file is back, and
  ends with the same error. Start a new run to convert it again.
  The same goes for a file that another job has converted since the prior job. The error names that
  job. If it was interrupted, resume it. Otherwise a new run goes on with the newer version. A file
  that the other job finished for the same policy version is left out without an error, but still
  counts as `failed` in the resumed job, which did not finish it. It is delivered as the other job was
  told to, not with the output folder of the resumed job.
  If the other job stopped after it converted a file but before it recorded that phase, the whole
  resume is still refused. Resume that other job first. If another step of that phase had failed, this
  does not help: the prior job cannot be resumed any more, also not for its other files. The other job
  can still be resumed for its other files. A new run works on the present version of each file, but
  does not make up for the phases that were missed.
  If the prior job is still `open`, for example after a power cut, the resume cancels it with the
  reason "continued by job N". Nodes then get none of its waiting steps any more. A step that a node
  already runs is not stopped and can still finish, beside the same step of the new job. So stop the
  prior executor first, and also the node agent if it still works on such a step.
  If a resume was interrupted too, resume that newest job, not the first one again: only the job
  that you name is ended. After a power cut, `voom job list --state open` shows it.
  Omitting the flag starts fresh execution.
- **A frozen tool is stopped after ten minutes.** When FFmpeg or ffprobe uses almost no processor time
  and moves almost no data for that long, the step fails with "froze" and is tried again (ADR
  [0179](../adr/0179-a-frozen-tool-is-stopped.md)). This
  works on Linux only, and not when FFmpeg runs in a container behind a wrapper, while a tool waits
  for storage, or for the ffprobe run that compares copied audio. On a FUSE mount, such as rclone or
  s3fs, most waits other than reads are only noticed when the kernel shows them in
  `/proc/<pid>/task/<tid>/wchan`.
- **A video step can end with the original kept.** That is not a failure: the phase is recorded as
  `skipped`, and later phases go on with the original. `voom file explain` shows the reason and the
  numbers. Later runs skip the step while the file and the video settings are the same. When a later
  phase of the policy changes the file, such as its audio, the next run tests the video once more. To convert
  these videos again, start a run with `--retest`; it applies to all files of the run. Together
  with `--resume-job-id` it does not repeat phases that the failed run finished. The settings
  `max_size_percent`, `goal` and `quality_target` can lead to this; see "Size limit" and
  "Quality target"
  ([ADR 0174](../adr/0174-a-video-step-can-keep-the-original.md)).
- **`verify artifact` is a durable read-only phase.** A successful phase reports
  `outcome: "verified"` without advancing the file version. Both
  `compliance execute` and `compliance report --job-id` include the persisted
  verification id, expected and observed facts, worker, status, and any failure
  code. A resumed run reuses that evidence instead of verifying the same phase
  again. It needs a phase of its own: a policy that has it in one phase with another
  media step is refused with `verification_needs_own_phase`, and a stored version
  like that no longer runs. Put it in a later phase that depends on the other one.
  Finish or resume jobs with such a policy before an update that brings this rule: they cannot be
  resumed after it, and a file that they had already converted is then not delivered. `unfinished` lists
  it only if the phase that converted it was recorded.
  In that report, `file_phases[*].outcome` and produced artifact IDs are the
  execution results. `phases[*].report` is the compliance snapshot captured for
  that phase, and `latest_phase_index` points at the highest-ordinal phase
  snapshot. A completed file phase can therefore carry an earlier
  `noncompliant` check that explains why work was planned; use the file-phase
  outcome and produced IDs to confirm what committed.
- **Empty / all-non-video scan:** the input set is empty and `execute` is a no-op
  reporting zero planned / zero committed.
- **Scale:** with `--output-dir`, size staging for intermediate and terminal artifacts across at most
  `--max-in-flight-files` active pipelines. While a step commits, its output is there twice.
  Without it, size staging for every result of the run. Transcodes are long-running.

For example, resume the latest stopped attempt with its original settings:

```sh
voom compliance execute \
  --policy-version-id <version_id> \
  --input-set-id <input_set_id> \
  --resume-job-id <prior_job_id> \
  --max-in-flight-files 4 \
  --output-dir <original_output_root>
```

Phase/ticket references and verification evidence survive resume. The
`audio_extract_outputs` and `audio_synthesis_companions` arrays keep their
current-job meaning; they do not aggregate outputs from earlier jobs.

## Mid-run monitoring

A whole-library `compliance execute` can run for hours or days. The database is
opened in WAL mode, so a second `voom` process can read the same database
read-only while the run is in flight — reads never block the running writer.

- **Live signals (while `execute` is running):**
  - `voom worker list` — the workers currently registered and leased for the run.
    This concurrent read against the live database is exercised by the operator
    execution e2e test (`crates/voom-cli/tests/e2e/operator_execution_e2e.rs`), which
    runs `worker list` against the same database while `compliance execute` runs.
  - The run's tickets and append-only events reflect in-flight per-file progress
    as work is leased and completed.
- **Recorded per-file breakdown (after the run records its summary):**
  `voom compliance report --job-id <job_id>` returns the run's
  `summary.progress` counts and the per-`(file, phase)` outcomes. The
  `summary.progress` object is:

  ```json
  "progress": { "total": 12, "completed": 9, "failed": 1, "skipped": 2, "remaining": 0 }
  ```

  `total` is every input file. A file that finished the whole policy counts as
  `completed` or, when no phase had anything to do, `skipped`. A file whose
  latest phase was blocked, or that a resume left out as described above, counts as
  `failed`. `remaining` is every other file: not started, stopped partway, or not yet delivered. It is
  `0` for a successful run.
  When a failure stops the whole run (the default), the file that failed also
  counts as `remaining`: it did not finish, and a resumed run tries it again.
  The same `progress` object is in the `execute` command's own output.

  A new run does not make up for phases that an earlier job missed. If that job converted a file
  and was then interrupted, or a later step failed, the new run finds the converted version, may have
  nothing to do and counts the file as `skipped`. Its output then lists the file under `unfinished`:

  ```json
  "unfinished": [{ "branch_id": "movie.mkv", "file_version_id": 42, "unfinished_job_id": 7 }]
  ```

  Resume that job with `--resume-job-id 7` to do the missing phases and deliver the file. Use the
  settings of that job, as described above for a resume, not those of the new run. This does not make
  the new run fail. That resume leaves out, without an error, the files that the new run finished for
  the same policy version. It can also be refused as a whole, as described above. The job named is
  never a resume that left the file out because its result was lost or outdated, so it can be an
  earlier one than the latest attempt. Only `execute` shows this list, not `report --job-id`. A file
  is not listed if the earlier job stopped inside the phase that converted it. If another step of
  that phase was still missing, a resume leaves the file out as well. A resume also does not list a
  file that has a newer version than the one the resume knows.

  A file that the policy blocked after an earlier phase had converted it is not listed either, if the
  job got to the end of that file. The result of that job shows it as `blocked`. A resume does not
  try the blocked phase again. A new run can count the file as `skipped`, for example when the
  blocked phase runs only after an earlier phase has changed the file.

  `summary.dispatch_count` is how many times work was handed to a worker, on any node.
  A second attempt after a crash counts again, and so does an audio extraction or synthesis that reuses an
  earlier result. `summary.per_operation` has the same count for each operation.
  Its `failure_count` counts failed attempts of steps that the control plane hands to its own
  workers. For the steps of a node agent it counts only steps that failed for good.

  This is a **recorded-run breakdown, not a live ticker**: the workflow summary
  and per-file-phase rows are written once, when the run finalizes (or when a
  partial-failure run finalizes what committed). `report --job-id` therefore
  reports `not found` for a job that is still running and has not yet recorded a
  summary; use the live signals above to watch a run in progress, and
  `report --job-id` to read the recorded breakdown of a run (or a resumed run's
  last recorded summary).

### Cancel queued work

To stop an open job from dispatching more work, run:

```sh
voom job cancel \
  --job-id <job_id> \
  --reason "operator requested stop"
```

Success is the standard single JSON envelope with `command: "job"` and a job
whose `state` is `cancelled`. Missing jobs return `NOT_FOUND`; jobs that are
already succeeded, failed, or cancelled return `CONFLICT`.

Cancellation preserves pending and ready ticket rows as audit evidence, but
those tickets are no longer candidates and cannot acquire a new scheduler
lease. Inspect them with `voom ticket list` and inspect existing leases with
`voom scheduler leases list` or `voom scheduler leases show --lease-id <id>`.

Cancellation does not preempt work that already has a held lease, and there is
no scheduler-lease force-release or worker-abort CLI. A held operation may
finish after the parent job is cancelled. Stop the owning node agent separately when the worker process itself must stop; do not treat
the cancellation envelope as proof that it stopped.

### Work left behind by a failed run

When a run stops on a fatal error, its job becomes `failed` and the same rules
apply as after a cancellation:

- **Pending and ready tickets stay in the database.** They record what was
  planned. A pending ticket may still become ready when running work it depends
  on finishes, but none of them can start: a ticket whose job is no longer open
  cannot acquire a lease. No cleanup is needed.
- **Work that is already running may finish.** An encode can keep a machine busy
  for a while after its run has failed. To stop it, stop the owning node agent.

A resume opens a new job with its own tickets. The failed job's leftover tickets
stay under that job.

Worker output that VOOM kept (see "Worker output in staging") is outside `.committed/`, in
`workflow-<job_id>-…` and `operation-…` folders. You can delete these folders by hand once no job is open, no node agent is working, and
`voom artifact list --state <STATE>` shows nothing for `staged`, `verified` and
`recovery_required`: an unfinished commit still needs its file. Do not delete `.committed/`: it holds results that a resume uses.

A run that was interrupted or crashed may leave its job `open` instead, and its
ready tickets can then still start. Check with `voom job show --job-id <JOB_ID>`.
If the job is still open and nothing is running it, resume it, which also ends it, or cancel it with
`voom job cancel --job-id <JOB_ID> --reason <REASON>`.

### Find out why a file was changed, skipped or blocked

`voom file explain "<path>"` shows what VOOM decided about a file and what it did. The path can be a
file in the library or a delivered output. If the same path exists on more than one storage root, the
command names them and asks for `--root <ROOT_ID>`. The output has:

- `versions`: the file and the files it was made from, back to the original.
- `runs`, newest first. Each phase lists its `decisions`, with the facts, conditions and values that
  were seen, and its `work`, with every attempt, failure and command.
- `checks`, newest first: each `voom original check` of the file, with its result and commands.
- `scoring`, newest first: each `voom quality score` of the file, with its commands. `voom quality show`
  has the scores.
- `replacements`, oldest first: each `voom original replace` of the file, and what became of it.
- `scan_commands`: the FFprobe commands of the scans that found the file.

If VOOM refuses to run a phase as planned, its decisions can say `run` although nothing ran. The
reason is in the output of the command that started the run. If several files failed, that output and
the job's `job.failed` event hold only the first failure; the others are only in the log.

Each command has a `command_line` that you can paste into a shell. It names the original output path,
so change that path first. Some commands read temporary files that no longer exist. For a remux,
leave out `--global-tags` and the file after it.

Every file that VOOM converted has a short tag of up to four entries: `VOOM_VERSION`, `VOOM_POLICY`,
`VOOM_ENCODER` and `VOOM_RECORD`. In extracted OGG audio, `ffprobe` shows them on the audio stream.
`VOOM_ENCODER` describes the video encode and is missing if VOOM did not encode
the video. If you have only the file, read its `VOOM_RECORD` and use
`voom file explain --record <ID>`.

Work done before this version has no recorded decisions and no tag
([ADR 0168](../adr/0168-record-decisions-and-tag-conversions.md)).

### Check a converted file against its original

`voom original check "<path>"` finds out whether a converted file is complete. The path can be the
converted file or its original. If an original has several converted files, name the one to check;
otherwise the newest is taken. The command changes no file.

It lists everything in the original, decodes the converted file to its end and compares the two. The
answer has `passed` and, under `result`, the `problems` with the numbers behind them: a cut or damaged
original, decoding errors, missing pictures, missing audio, or a track with other times. The
exit code is 0 if the file passed and 2 if not. A film takes minutes. With `--no-wait` the command
ends at once, and `voom file explain` shows the result later.

The FFmpeg worker of the node that owns the files needs `check_finished_file` in its `operations`.
Add it, start the agent again and repeat the command if it says that no worker can compare files.
The check does not judge picture quality and cannot find all damage. For example, a cut `.ts`,
`.mpg`, `.vob` or `.ogv` file looks complete ([ADR 0183](../adr/0183-check-a-finished-file-against-its-original.md)).

### Score the picture of a converted file

A policy can have every converted file scored, see [Minimum quality](#minimum-quality). To score a
file at any time:

`voom quality score "<path>"` compares the picture of a converted file with its original and stores
the scores ([ADR 0189](../adr/0189-scorers-are-workers.md)). It changes no file. The path can be either
file, and the original can be a held one. `--job <JOB_ID>` scores every converted file of a job. An
episode takes about five minutes. With `--no-wait` the command ends at once.

The FFmpeg worker has these scorers:

| Scorer | Measures | Meaning |
|---|---|---|
| `vmaf` | `average`, `worst_scenes` | likeness to the original, up to 100. `worst_scenes`: one scene of twenty is worse |
| `banding` | `new`, `original`, `added` | visible steps in smooth areas such as skies, 0 to 24. About 5 is slightly annoying |
| `xpsnr` | `average`, `worst_scenes` | likeness in dB, measured another way |

You can [add your own](../quality-scorers.md).

VMAF does not see banding, so look at both. Without `--scorer <NAME>` all scorers of the node's workers
are used.

`voom quality show "<path>"` shows the newest scores with the times of the weakest scenes.
`voom quality list` shows the newest scores of every file. If you still have to decide about a file, both
show the scores that did not pass. If a file was converted once more, `list` can have a line for each
version that was scored. A line whose own file is gone names the newest file that was made from it, and
files that are gone altogether are left out. `--require` keeps only the files that miss a limit, the worst first. This uses the stored scores and is fast:

```bash
voom quality list --require "vmaf.worst_scenes >= 88" --require "banding.added <= 2"
```

The exit code of `score` is 2 if a scorer failed; the reason is in the output, together with the scores
of the others. `banding` cannot judge very small pictures, such as 176x144. HDR video is not scored. A check that no worker has
started ends when the original is replaced or put back, or when the file is accepted or rejected.
Request it again if you still want it.

If the policy that made the file has limits, they apply here too. The result then has a `verdict`, and
`missed` names the limits that were not met. Other files get numbers only.

A held original is not deleted while a check of it waits or runs, for seven days at most.

A worker of the node that owns the files needs `score_quality` in its `operations`. Add it to the
FFmpeg worker and start the agent again. When it starts, the worker tests what its FFmpeg can do and
leaves out scorers that do not work. `banding` needs a libvmaf with CAMBI.

### Write a report with pictures

`voom quality report --job <JOB_ID> --output <FILE>` writes one HTML page about the converted files of a
job, which any browser shows:

```bash
voom quality report --job 12 --output report.html
```

The page lists every file with its result, its size before and after, and its scores beside the limits.
Files that need a look come first. Below the list, each file has pictures of up to three of its weakest
scenes. Switch between the original and the converted file to see the difference. The page has no
scripts and loads nothing, so you can send it to someone else. It contains the paths of the files.
Each file adds up to 180 kB, so the page of a job with 1,000 files can have 180 MB.

The pictures are smaller and more compressed than the videos, both in the same way. Judge fine detail
and motion in the video itself.

The command changes no video and does not score. Files without scores are listed under `not_scored`;
`voom quality score --job <JOB_ID>` scores them. `without_pictures` lists the scenes without pictures and
the reason, for example when the original was deleted. The exit code is 2 if one of the two lists has
entries; the page is written all the same. An existing file is never replaced.

The FFmpeg worker of the node that owns the files needs `take_pictures` in its `operations`. Add it and
start the agent again. The pictures of a scene are taken once and kept in the database, up to 60 kB for
each scene, so later reports have them also after the original was deleted.

### Decide about a file with low quality

`voom compliance execute` lists the converted files that did not pass under `low_quality`, the worst
first. These commands show them later, also while a run goes on:

```bash
voom quality list --verdict low
voom quality list --verdict not_scored
```

`--verdict` can also list a file that is gone, without a path, for example when its original is not in the
library any more.

Each file has a `verdict`:

| Verdict | Meaning |
|---|---|
| `passed` | all limits were met |
| `low` | a limit was missed |
| `not_scored` | a scorer with a limit gave no result. `missed` has the reason |

There is also an open issue of the kind `low_quality` for each file that did not pass. Look at the
weakest scenes in a [report](#write-a-report-with-pictures), or find their times with
`voom quality show "<path>"` and compare them in a player, then decide:

- `voom quality accept "<path>"` keeps the converted file. It can replace its original now.
- `voom quality reject "<path>"` keeps the original. Later runs leave it alone unless they get
  `--retest`. The converted file stays on the disk, and the answer has its `path`: delete it if you
  do not want it, since a scan that covers its folder takes it in as a new file.

Both close the issue. They also work while a check waits for a worker, but not while one runs. A
decision counts until the file is scored again. `voom quality score` scores a
file again, for example after a scorer failed.

If the converted file has replaced its original already, `reject` is refused; `voom original undo` puts
the original back. With `on_low: review`, a held original is not deleted until you have decided,
also while a new check waits.

### Replace an original with its converted file

VOOM adds converted files and leaves originals alone until you ask for more. To let converted files
take the place of their originals, allow it for the library root first:

```
voom library root update --root-id <root_id> --hold-originals-days 30
```

This is the number of days that a replaced original is held at least. Then:

```
voom original replace "<path>"
voom original replace --job <job_id>
```

The first form takes the path of the original or the converted file. The second takes every file of a
job that has a converted file. For each file, VOOM checks the converted file against its original as
described above, copies it beside the original, moves the original to the folder `.voom-held` of the
library root, and gives the converted file the original's name, date and permissions. The former
converted file in the output folder is removed. No step overwrites a file.

A file stays as it is, with a reason, when the check finds a problem, the converted file has fewer
audio or subtitle tracks and no remux step chose them, a later phase of its job failed, its policy has
a [minimum quality](#minimum-quality) that it missed or that was not checked, the new name is taken,
the original was changed or has several hard links, or the file is locked, scanned or
still worked on. The exit code is 2 when a file was not replaced; the other files of the job are.

`voom original undo "<path>"` or `voom original undo --job <job_id>` puts the original back and moves the
converted file to `.voom-held`. Later runs leave that original alone unless they get `--retest`.
To replace it after all, convert it again in a run with `--retest`. Until then `replace` refuses it
and says so.
A converted file that is still in the output folder stays there: delete it if you do not want it, since
a scan that covers that folder takes it in as a new file.

`voom original list` shows every replacement: where the original is held, and until when. With
`stuck: true` the files were left half way, for example because the storage went away. Both files are
still there. Put the `reason` right and repeat `replace`, or use `undo`. If an undo got stuck, repeat
`undo`.

An undo is refused while a new file is at the path you name, or at the place of the converted file.
Move the new file away, scan the library root and repeat the undo.

Do not move or delete files in `.voom-held` yourself
([ADR 0184](../adr/0184-replace-originals-with-a-holding-folder.md)).

### Replace originals during a run

```
voom compliance execute --policy-version-id <id> --input-set-id <id> \
  --output-dir <dir> --replace-originals
```

Each original is replaced after its file is finished and compared with it, as described above. The
result lists those it tried to replace under `replacements`. One with an `error` was not replaced, or was left half way;
this does not fail the run. Every library root of the files needs a holding time, or the run does not
start. With `--safety-policy`, the policy must allow the commit mode `replace`.

The run replaces only originals that it converted itself. A run with `--resume-job-id` also replaces
those that the interrupted run converted, also if that one had no `--replace-originals`. It does this
one file after the other, before it converts anything, which can take long for many files. Use
`voom original replace --job <job_id>` for files that another job converted. A file that is listed under
`unfinished` is refused as "not a finished file" until the job named there is resumed and finishes it.
Files that the policy blocked partway are refused as well, although `unfinished` does not list them.
So are files that were converted in a phase with another step that failed, or, by an earlier VOOM
version, in the same phase as `verify artifact`. A resume does not change that. Give each step that
changes the file a phase of its own.

### Delete held originals

A held original can be deleted when the holding time of its library root is over, and so can a
converted file that an undo moved to `.voom-held`. After that the replacement cannot be undone. Every
`compliance execute` has such files deleted while it runs. To do it without a run:

```
voom original purge
```

Before each deletion the node agent reads the held file and the file that stays, and compares both
with what VOOM recorded. If one is missing or different, nothing is deleted. The command lists
every file with its state. One that was not deleted has the `reason`, and the exit code is 2.

Files are deleted one after the other. Those that still wait have `deletion_requested: true` in
`voom original list`. To keep them, make the holding time longer, or use `undo` or a lock for single
files. That works for every file but the one with the state `deleting`.

An undo that is refused or fails does not keep the original: if its holding time is over, it can be
deleted before you try again. Make the holding time longer first, then repeat the undo.

Held files use as much space as before. `voom original list` shows under `storage` how many bytes they
have in each library root, and how much is free. To have them deleted sooner, make the holding time
shorter with `voom library root update --root-id <root_id> --hold-originals-days <days>`. It also applies
to files that are held already.

A run starts no more files when the library root of an original, or the one that contains
`--output-dir`, has less than 5 % free space. It waits for active files and for deletions in that
library root. If there is still too little space, the run fails and says how much is free and how much held files
use. Free some space, then go on with `--resume-job-id`
([ADR 0185](../adr/0185-delete-held-originals-after-a-waiting-time.md)).

### Before you share output

Failure reasons, command output, logs, reports and database copies can contain file paths
from your machines. A path often shows a media title, a user name or a share name. VOOM
may shorten a long reason but never removes paths from it
([ADR 0161](../adr/0161-local-paths-in-failure-reasons.md)). The database also holds the full
command of every FFmpeg, FFprobe and mkvmerge run
([ADR 0167](../adr/0167-record-every-tool-run.md)), and `voom file explain` prints them.

Before you post any of this outside your installation, for example in a bug report:

- Replace paths, file names, media titles, user names, host names and addresses. Use the
  same stand-in for the same value, such as `<file-1>`, so the text can still be followed.
- Keep error codes, failure classes, version numbers and the error message itself.
- Do not attach a database copy. It holds the paths and titles of the whole library.

## Output layout

Outputs mirror the source tree. Each terminal artifact lands under
`--output-dir` at the source's path relative to the run's common source root —
a source at `<root>/S01/episode.mkv` promotes to
`--output-dir/S01/episode.mkv` (issue #197). Sources sharing a basename
across different subdirectories therefore land at distinct destinations instead
of colliding. The phase-barrier branch IDs are also disambiguated from the
source-relative path for colliding stems (issue #199), so a whole-library run can
include files such as `S01/episode.mkv` and `S02/episode.mkv`. A
single-directory run (no shared subtree) promotes flat, as before.

## Known limitations

The executable primary-audio example is
[`audio-primary-compatibility.voom`](../../crates/voom-policy/fixtures/policies/audio-primary-compatibility.voom).
Its dependent phases retain English and unknown/untagged audio, ensure a compatibility
track, place that track first among audio with the sole audio default, then verify the
artifact. Video, retained originals, commentary, subtitles, and attachments remain present.
Source ranking uses the first English non-commentary original by provider index, with
unknown/untagged originals as fallback. An existing compatible ranked original or associated
companion avoids another encode. Audio placement preserves non-audio positions and order.

The sample requires the existing FFmpeg, ffprobe, and MKVToolNix workers. AAC preserves
mono/stereo. EAC3 preserves supported three-through-six-channel layouts; 7.1 produces
5.1(side). The exact admitted layouts are recorded in [ADR 0111](../adr/0111-primary-audio-compatibility.md).
Missing source facts, no eligible original, unsupported channel/layout pairs, and invalid
companion associations produce explicit compatibility diagnostics rather than guessed
conversions. An ensure failure prevents dependent placement; retention in an earlier phase
may already have committed. Ordinary synthesis keeps its existing non-default behavior.

Install supporting policy, planner, control-plane, agent, probe, and media-worker binaries
before admitting policies with the new operations. Old readers cannot parse the new durable
variants. Before rollback, stop admission of these policies and drain or quarantine affected
work through existing authority; preserve canonical lineage. Reapplication to re-probed
outputs reuses the compatibility identity. This sample does not perform a real-library run
or produce library-wide before/after reports.

- A video conversion turns a Matroska WebVTT subtitle track into SRT, because FFmpeg
  cannot copy or read it. Text, timing, language, title and flags are kept, and so are
  italic, bold and underline. Other styling, positioning, speaker names, cue names and
  cues that last no time are lost. The worker reads the source once more for each
  such track. An audio conversion of a file with such a track still fails.
- Video and audio conversions to MKV keep JPEG, PNG, GIF and TIFF covers as attachments, after the
  other attachments. An MP4 file with a cover in another format, such as BMP, is refused. In MKV,
  images of other formats are ordinary attachments and are kept.
- Matroska cannot hold the text subtitles of an MP4 file (`mov_text`). A video or audio conversion
  to MKV turns them into SRT. Text, timing, language, title, flags, italic, bold, underline,
  colour and size are kept. Positions are lost.
- Conversions keep the titles of video, audio and subtitle tracks of an MP4 file, and scans read
  them, so that a policy can recognise a commentary track by its title. FFmpeg 8.0 and older do not
  read these titles, so they are lost with them. A title that only the handler name of the track
  states is not used. A file scanned by an older version has no such titles in its record until it
  is probed again. MKV files that an older version converted have lost the titles.
- Extracted audio of same-stem, different-extension siblings in one directory can
  still collide at output promotion. Scope the run to one sibling or choose an
  output directory that does not already contain the rendered artifact name.

## Teardown

Close terminal A's stdin or send SIGINT/SIGTERM to the bootstrap helper. It stops
and reaps its agent and API, removes its temporary credential, and records shutdown
results under `bootstrap-evidence`. Keep the database, logs, staging and outputs until
the operator decides retention. A shutdown error is a failed acceptance run.

## run-local stdout contract

Unlike every other `voom` command — which emits exactly one JSON envelope per
invocation — `voom worker run-local` is a long-running foreground supervisor, so
its stdout is a **two-line contract** over the worker's lifetime, in this order
and with nothing else interleaved (all logs go to stderr):

1. A **bare readiness line**, emitted once the bundled worker has bound its
   endpoint and been registered for discovery. It is not wrapped in the standard
   envelope (no `schema_version`/`command`):

   ```
   {"status":"ready","worker_id":12,"kind":"ffmpeg","endpoint":"127.0.0.1:53017"}
   ```

   Wait for this line before dispatching work; gate on `status == "ready"`.

2. The **standard retirement envelope**, emitted once on shutdown (Ctrl-C,
   SIGTERM, or stdin EOF) after the worker row is retired:

   ```
   {"schema_version":"0","command":"worker","status":"ok",
    "data":{"worker_id":12,"kind":"ffmpeg","status":"retired"},...}
   ```

   If retirement fails, line 2 is an error envelope (`status:"error"`) instead.

A consumer can therefore read stdout as: one readiness line, then exactly one
terminating envelope. This contract is enforced end-to-end by
`crates/voom-cli/tests/e2e/run_local_stdout_contract.rs` and specified in
`docs/specs/run-local-stdout-contract.md`.

For opt-in PCM16/24 in Matroska, build and configure the paired
[container FFmpeg tools](../../containers/ffmpeg/README.md). The storage-owning
worker runs the containers; source/staging roots stay on that owner.

Container launchers also need explicit per-worker `dependencies.ffmpeg_profile`
and `dependencies.ffprobe_profile` values of `container`. Both default to `native`,
so native and container workers can share one node. Direct/local worker invocations
select the equivalent `VOOM_FFMPEG_PROFILE` and `VOOM_FFPROBE_PROFILE` overrides.
See the container tools guide for the mixed-tool readiness bounds and downgrade steps.
