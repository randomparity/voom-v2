# VOOM - Video Orchestration Operations Manager

## Purpose

This document specifies a from-first-principles architecture for a Rust-based
video library manager. The product manages video libraries through policy-driven
planning, durable job execution, out-of-process providers, remote nodes, and
agent-friendly interfaces. It supports CLI workflows, daemon operation, a web
interface, remote workers, plugin extensibility, durable media identity, and
production-grade observability. It also treats asset bundles, external-system
sync, durable issues, quality scoring, and runtime use locks as control-plane
concepts.

## Product Influences

TDarr demonstrates the value of distributed transcoding nodes, worker pools,
health checks, and operational controls around scan/watch behavior. Its model
shows that node scheduling and resource specialization must be early design
concerns, not later deployment details.

FileFlows demonstrates the power of reusable processing flows, branches, and
pluggable processing nodes. Its visual-flow model is flexible, but this design
chooses declarative policies and typed plans because they are easier to validate,
review, diff, test, and operate through CLI or agents.

Unmanic demonstrates a useful staged processing lifecycle: detect work, process
through worker plugins, use a cache, and then post-process. This design borrows
the lifecycle discipline and cache/staging safety, while replacing plugin-stack
execution with durable tickets and typed plans.

VOOM demonstrates the right product neighborhood: Rust, declarative media
policies, FFmpeg/MKVToolNix execution, SQLite state, CLI, web UI, and plugin
extensibility. This design deliberately avoids making an event bus the primary
work-routing mechanism. Work is routed through durable jobs and leases; events
record facts.

Plex and Jellyfin demonstrate the importance of playback-aware variants,
optimized versions, active playback state, and library refresh integration. A
video manager should not replace, move, or delete files that users are actively
watching.

Radarr, Sonarr, and Bazarr demonstrate that external applications often hold
useful identity, quality, subtitle, and wanted/missing state. This design treats
those systems as evidence and sync providers, not as hidden side effects inside
plugins.

tinyMediaManager and related media managers demonstrate that sidecar assets
such as NFO files, posters, trailers, and artwork are part of the managed
library experience. This design models those as bundle members instead of
untracked files next to the video.

Autoscan-style tools demonstrate that external library refresh and remote path
mapping are operational state. Refreshes, path maps, visibility, and sync
failures belong in the control plane.

Reference URLs:

- TDarr: <https://docs.tdarr.io/docs/>
- FileFlows: <https://fileflows.com/docs>
- Unmanic: <https://docs.unmanic.app/docs/using_unmanic/getting_started/>
- VOOM: <https://github.com/randomparity/voom>
- Plex Media Optimizer:
  <https://support.plex.tv/articles/214079318-media-optimizer-overview/>
- Plex Webhooks: <https://support.plex.tv/articles/115002267687-webhooks/>
- Jellyfin movie versions: <https://jellyfin.org/docs/general/server/media/movies>
- Bazarr setup: <https://wiki.bazarr.media/Getting-Started/Setup-Guide/>
- Autoscan docs: <https://docs.saltbox.dev/apps/autoscan/>
- tinyMediaManager features: <https://www.tinymediamanager.org/features/>

## Selected Architecture

Use a distributed control-plane-first architecture.

The control plane owns durable coordination. It stores policies, plans, jobs,
leases, nodes, artifacts, bundles, events, issues, scores, external-system
links, approvals, and audit history. It never directly executes media
operations. Every provider, including bundled providers, runs out of process and
speaks the same versioned worker protocol.

The core lifecycle is:

```text
Policy -> Plan DAG -> Durable Tickets -> Scheduler Leases -> Worker Results
                                      |                                |
                                      v                                v
                              Append-only Events              Owner-Node Commit
```

Jobs and tickets are the source of execution truth. Events are append-only facts
for audit, metrics, UI updates, debugging, and optional reactive behavior. Events
do not claim, lease, or execute primary work.

This architecture is intentionally more explicit than a pure event bus. It keeps
CLI, daemon, API, web UI, local workers, remote nodes, synthetic workers, and
future plugins on one execution path.

For node-owned storage, the control plane is byte-blind (ADR 0050). It owns
coordination, safety authorization, and durable catalog truth but does not open
media, staging, output, backup, or recovery roots. One pull-based node agent per
host owns local root resolution and supervises every byte-touching worker.
Provider-relative locations are meaningful only inside their storage root.

## Design Principles

- Durable jobs route work; events record facts.
- All providers are out-of-process workers from day one.
- Built-in workers and third-party workers use the same protocol.
- Remote nodes are an early milestone, not a future migration.
- Synthetic providers are first-class contract clients and test infrastructure.
- Durable media identity is separate from paths, hashes, and storage locations.
- Identity evidence is stored as product data, not discarded as temporary match
  state.
- Asset bundles make sidecars, generated files, and primary media part of one
  durable user-facing unit.
- External systems, path mappings, and refresh jobs are durable control-plane
  state.
- Issues are durable findings with severity and priority, not transient log
  messages.
- Quality scoring uses named profiles so libraries can define "best"
  differently.
- Runtime use leases protect active playback, scans, manual locks, and risky
  commits.
- Policies describe desired media outcomes.
- Scheduling policies describe operational preferences.
- Safety policies describe approval, backup, verification, and rollback rules.
- Artifact handles abstract over local paths, shared mounts, object stores, and
  staged files.
- The storage-owning node performs final commit under a durable control-plane
  intent and fence. Workers produce staged artifacts.
- A byte-touching ticket is hard-gated to the owner of every referenced root;
  network transfer is not an implicit fallback.
- The first executable milestone proves the control plane without real media
  tools.

## Non-Goals For The First Product Line

- A visual workflow engine as the primary policy model.
- Event-bus-based work claiming.
- In-process executor fast paths.
- Worker-specific special cases in the scheduler.
- Direct original-file mutation by default.
- Plugin-defined arbitrary untyped JSON operations in the first DSL.
- External-system writes hidden inside provider-specific side effects.
- Automatic deletion or archiving based only on identity suggestions.
- A mandatory external database for home deployments.

## Core Components

### Control Plane

The control plane is the durable source of truth. It owns:

- SQLite database and migrations.
- In-memory SQLite test mode using the same schema and repositories.
- Library configuration.
- Durable media identity registry.
- Identity evidence registry.
- Asset bundle registry.
- External system registry.
- Issue registry.
- Quality scoring registry.
- Policy registry.
- Job queue and leases.
- Node registry (Sprint 7 — see Sprint 1 design for the interim
  `workers` table that absorbs remote/local/synthetic distinctions
  via its `kind` column).
- Artifact catalog.
- Runtime use leases.
- Event log.
- Approval and safety state.
- REST API.
- CLI command handlers.
- Web UI backend.

The control plane should expose clean storage boundaries for jobs, leases,
events, artifacts, policies, nodes, and library state. SQLite is the default
database, but the schema and transaction model should preserve a credible path
to Postgres if a future deployment profile needs it. Stable media, asset,
version, and location identifiers must be used throughout the control plane so
renames, moves, storage-provider changes, remuxes, transcodes, archives, and
restores do not break history.

### Policy Compiler

The policy compiler parses declarative media policies into a validated phase
DAG. V1 uses a small fixed operation vocabulary:

- scan library
- probe file
- hash file
- identify media
- score quality
- sync external system
- back up file
- remux/containerize
- transcode video
- transcode audio
- edit tracks
- extract audio
- verify artifact
- commit artifact
- delete artifact

Later plugin packages may register namespaced typed operation schemas, such as
`whisper.transcribe_audio` or `acme.detect_commercials`. The compiler validates
those operations against registered schemas. Extensibility must stay typed,
inspectable, and reject invalid policies before execution.

### Planner

The planner compares a stored `MediaSnapshot` for a `FileVersion` to a compiled
policy and emits:

- `ComplianceReport`: whether the file satisfies the desired state and why.
- `ExecutionPlan`: a full phase DAG of durable tickets.
- Resource estimates: CPU, GPU, disk, network, expected duration, and temporary
  storage.
- Artifact expectations: inputs, outputs, checksums when known, durability, and
  commit targets.
- Safety gates: backup required, approval required, verification required, and
  rollback behavior.

The planner builds the full DAG upfront so the scheduler can reason about
resources and future dependency unlocks. The system revalidates at phase
boundaries and supports bounded replanning when produced artifacts change
downstream assumptions.

### Identity Registry

The identity registry separates logical media identity from file lineage,
content revisions, and storage locations. It owns:

- `MediaWork`: a logical title or recording, such as a movie, episode, or
  personal video.
- `MediaVariant`: a user-meaningful retained variant of a work, such as HD, 4K,
  theatrical cut, director's cut, remaster, mobile encode, or custom label.
- `AssetBundle`: the user-facing bundle of primary media and sidecar assets for
  a media variant.
- `FileAsset`: a durable managed file lineage that survives rename, move,
  remux, transcode, archive, restore, and storage-provider migration.
- `FileVersion`: an immutable byte/content revision under a file asset.
- `FileLocation`: current and historical locations for a file version.
- `IdentityEvidence`: auditable assertions from users, policies, paths,
  external databases, hashes, runtime similarity, frame matching, and plugins.

The default posture is conservative. Ingest preserves every discovered
`FileAsset`. The system may create provisional `MediaWork` and `MediaVariant`
records when identity is uncertain, but it must not archive, delete, or collapse
variants unless an explicit policy authorizes that action.

Identity evidence providers can suggest work matches, variant labels, duplicate
relationships, and external IDs. Policies decide which suggestions are
actionable.

### Asset Bundle Registry

The asset bundle registry tracks the files that together represent a
`MediaVariant`. A bundle can contain:

- primary video assets
- internal container tracks recorded in media snapshots
- external subtitle assets
- external audio assets such as commentary tracks
- posters and artwork
- NFO and metadata files
- trailers
- thumbnails
- transcripts
- generated logs and reports that should survive policy runs

Bundle identity belongs to `MediaVariant`, not to a single primary video file.
If a better encode replaces the primary video, the bundle survives. This allows
posters, commentary tracks, subtitles, and other sidecars to remain attached to
the retained variant.

Policies can target either a bundle or individual assets within a bundle. Bundle
transactions let the host commit or roll back related sidecar changes together,
such as renaming a primary video, subtitle, NFO, and poster as one operation.

### External System Registry

External systems are durable integrations, not private plugin state. The
registry tracks:

- system kind: Plex, Jellyfin, Emby, Radarr, Sonarr, Bazarr, filesystem, S3, or
  future providers
- connection profile and auth reference
- health status
- rate limits and budgets
- path mappings
- linked libraries
- linked media works, variants, bundles, assets, or external IDs
- supported sync operations
- visibility constraints for local and remote workers

Read-only imports from external systems can create identity evidence, quality
facts, issues, and external links. Writes such as library refresh, tag updates,
or remote deletion are durable jobs and must pass safety policy. External
path mappings are inputs to artifact placement and scheduler eligibility.

### Issue Registry

Issues are durable findings that may need attention, policy, or future work.
They are separate from jobs. A job is work to execute; an issue is a condition
that should be tracked until resolved, suppressed, or accepted.

Issue examples:

- `unknown_identity`
- `missing_subtitle`
- `duplicate_candidate`
- `policy_noncompliant`
- `health_failed`
- `external_sync_failed`
- `artifact_unavailable`
- `variant_retention_conflict`
- `worker_untrusted`

Issues have both severity and priority. Severity describes how bad the condition
is. Priority describes how soon the system should act. System defaults can rank
health failures high, storage-pressure duplicate candidates high, and optional
metadata gaps low. Users and policies can override priority.

### Quality Scoring Registry

Quality scoring compares assets, versions, and variants using named profiles.
Each library can choose its active scoring profile. For example:

- `balanced-home`
- `small-direct-play`
- `preserve-source`
- `anime-subtitle-focused`
- `4k-plus-hd-fallback`

Scores can include resolution, codec, HDR, audio layout, language match,
subtitle coverage, source quality, bitrate efficiency, file size, health status,
identity confidence, external custom-format scores, and user preference.

Scores are evidence-backed and versioned by provider, scoring profile, and
policy version. Retention policies can use them to keep the best version, keep
multiple purposeful variants, or archive lower-quality duplicates.

### Runtime Activity Registry

Runtime activity records active use of assets, bundles, versions, or locations.
These records are use leases. They may be advisory or blocking.

Use lease examples:

- playback from Plex, Jellyfin, Emby, or another client
- manual user lock
- external library scan
- active copy or backup
- worker-owned operation
- CLI or web UI maintenance lock

Playback leases block delete, archive, replace, or move commits by default;
the authoritative behavior lives in the `Commit Safety Gate` under
`## Runtime Use Lease Model`. They can also reduce scheduling score for heavy
reads from the same location. Manual blocking locks override automation.
Expired leases are cleaned up by the control plane.

### Scheduler

The scheduler leases ready tickets to workers. It considers:

- worker capabilities and grants
- node health and heartbeat freshness
- ticket priority
- issue severity and priority
- dependency unlock order
- artifact locality
- external path visibility
- storage and transfer cost
- quality scoring and retention goals
- runtime use leases
- measured throughput
- concurrency limits
- dynamic throttles
- scheduling windows
- safety requirements
- user policy overrides

The scheduler uses full-plan visibility for lookahead but does not permanently
bind every ticket to a node at plan creation. It leases dynamically at ticket
boundaries so nodes stay busy and failures can be handled without changing the
media policy.

### Artifact Resolver

Workers receive logical `ArtifactHandle`s and stable root/location references,
not assumptions about a shared path namespace. The artifact resolver turns
handles into access plans based on ownership, worker capabilities, and system
policy.

An artifact handle includes:

- artifact identity
- media work identity when known
- media variant identity when known
- asset bundle identity when known
- file asset identity
- file version identity
- size
- checksum when known
- privacy class
- durability class
- allowed access modes
- mutability
- source lineage

For `local_filesystem` roots, one durable logical node owns each root. The
resolver first hard-gates byte-touching work to the active incarnation of that
owner. Source, staging, output, backup, verification, and commit roots for one
operation must have the same owner. The node agent alone resolves a
provider-relative locator to an absolute child-worker path. An owner mismatch
or unavailable owner produces no dispatch.

After hard eligibility, the resolver may rank viable placements using:

- same-node locality
- shared mount availability
- object-store availability
- measured throughput
- latency
- current congestion
- monetary cost
- egress cost
- storage class
- safety constraints
- user-defined limits

The fastest, closest, least expensive safe backing store should be selected.
User policy may override the default optimizer.

ADR 0050's delivery implements only owner-local access for local filesystems.
Cross-node transfer, remote caching, object-store access, and archive/restore
remain future access modes and are never synthesized as a fallback.

### Worker Runtime

Every provider runs as an out-of-process worker. The worker protocol is
network-capable from day one, even when workers run on the same machine.

One pull-based node agent is the remote host boundary. A stable logical node
owns roots; each authenticated agent process is a fenced node incarnation.
Issue #417 delivers the leaf `voom-node-agent` process: it activates declared
workers, sends independent node and lease heartbeats, pulls explicit leases,
validates freshness before dispatch, supervises protocol-checked loopback worker
processes, and settles structured results. Restart changes the incarnation ID
without changing root ownership. The existing heartbeat-updated node row epoch
remains optimistic concurrency state, not an incarnation fence.

The delivered agent forwards the control plane's artifact access plan but does
not resolve owned roots or transfer/open media bytes. Issues #418 through #425
remain the future byte-local conversion: root persistence and activation,
owner-local scan/hash/probe, transforms and backup, storage-owner commit, and
removal of transitional control-plane filesystem access. Those capabilities
must not be inferred from the current `shared_mount` synthetic execution path.

Workers:

- register with the control plane
- advertise capabilities
- receive grants from the host
- heartbeat
- accept leases
- resolve artifact access plans
- stream structured logs and progress
- produce staged artifacts
- return typed results
- report failures with actionable categories

The control protocol should optimize for human and agent inspectability:
versioned HTTP plus JSON for commands and responses, with NDJSON or SSE for
progress streams. Large media bytes move through artifact handles, not through
the control protocol. Under ADR 0050, the control-plane process also never
opens those bytes itself.

### Event Log

The event log records facts:

- library scan started
- file discovered
- file missing
- file modified
- file asset created
- file version created
- file location changed
- asset bundle changed
- identity evidence recorded
- media work linked
- media variant linked
- external system linked
- external sync requested
- issue opened
- issue priority changed
- issue resolved
- quality score recorded
- use lease acquired
- use lease released
- probe completed
- policy evaluated
- plan created
- ticket ready
- ticket leased
- worker heartbeat missed
- artifact produced
- artifact verified
- commit completed
- job failed
- job completed

Events feed UI, metrics, audit, debugging, and optional reactive plugins. They
do not replace durable jobs or leases.

### Interfaces

All interfaces are clients of the same control plane.

The CLI must be agent-friendly:

- JSON input and output for all core commands.
- Dry-run mode.
- Plan inspection.
- Stable error codes.
- Machine-readable diagnostics.
- Human-readable table/plain modes where useful.

The daemon continuously monitors libraries, schedules jobs, manages remote
nodes, applies throttles, and recovers from crashes.

The web UI shows activity, queue state, library contents, compliance status,
plans, issues, asset bundles, external-system sync, node health, provider
capabilities, and library statistics over time.

## Worker Trust And Capability Grants

Workers advertise what they can do. The host grants what they are allowed to do.
The scheduler must use both.

Example:

```text
worker: basement-gpu-01
advertises:
  operations: probe_file, transcode_video, verify_artifact
  codecs: h264, hevc, av1
  hardware: nvidia_nvenc
  artifact_access: shared_mount, http

grants:
  can_execute: transcode_video, probe_file, verify_artifact
  can_access: library.movies.read, staging.local.write
  cannot_access: originals.write, backups.delete
  max_parallel:
    transcode_video: 2
    probe_file: 8
```

The scheduler enforces `max_parallel` per worker as a counting
semaphore at lease acquisition. The check-and-increment of the
worker's active-lease count for the requested operation happens in the
same transaction as the `ticket.leased` transition, so two schedulers
or two concurrent acquire calls cannot race past the same grant cap.
The SQL shape inside the IMMEDIATE acquire transaction is:

```sql
SELECT 1
  FROM workers w
 WHERE w.id = :worker_id
   AND (
        SELECT COUNT(*)
          FROM leases l
          JOIN tickets t ON t.id = l.ticket_id
         WHERE l.worker_id = :worker_id
           AND l.release_reason IS NULL
           AND t.kind = :operation
       ) < :max_parallel_for_operation;
```

An empty result aborts the acquire with `no eligible worker` (capacity
exhausted) and the scheduler tries the next candidate.

A remote node also has one limit on its active leases across all its workers,
checked in the same acquire transaction. The operator sets it as
`max_parallel_jobs` in the node agent's configuration. The agent sends it in
the activation request, and activation stores it in the transaction that
registers the workers, so the latest start decides. It defaults to 1; an
activation request that omits it means 1. A policy's artifact verification is
leased by the control plane instead of requested by the agent: the limit does
not hold it back, and its lease counts toward a node's active leases only when
one of that node's workers holds it.

Original-file write access is never implicit. Default execution produces staged
artifacts. The host verifies and commits.

In-place mutation is exceptional. It requires:

- explicit worker grant
- backup first
- pre-mutation snapshot
- post-mutation snapshot
- audit event
- rollback metadata
- policy permission

## Policy Model

Media policy describes desired file and bundle outcomes. Scheduling policy
describes operational behavior. Safety policy describes approval, backup,
verification, and rollback requirements. Node policy describes what workers may
access or execute. Retention policy describes which variants or duplicates to
keep, archive, or delete. External-system policy describes which integrations
may be read automatically and which writes require approval. Issue policy
describes severity, priority, suppression, and escalation rules. Scoring policy
selects the named quality profile used by a library.

Example media policy shape:

```text
policy "english-x265-mkv" {
  phase containerize {
    container mkv
  }

  phase transcode {
    depends_on: [containerize]
    video codec hevc {
      encoder auto
      quality crf 20
    }
  }

  phase audio {
    depends_on: [transcode]
    keep audio where language == "eng" and not commentary
  }

  phase verify {
    depends_on: [audio]
    require quick_decode
  }
}
```

### Policy DSL V1 Grammar

The first product-line DSL must be explicit enough to drive the full
real-media CLI milestone before daemon mode begins. Sprint 4 may ship an
initial subset, but Sprints 12 through 17 must close the fixed operation
vocabulary needed for real media mutation workers rather than leaving broad
policy semantics implicit.

The V1 grammar is block-oriented:

```text
policy <quoted-name> {
  metadata {
    requires_tools: [ffmpeg, ffprobe, mkvtoolnix]
  }

  config {
    languages: ["eng", ...]
    on_error: abort|continue
  }

  phase <identifier> {
    depends_on: [<identifier>, ...]
    run_if completed|modified <identifier>
    skip when <condition>
    on_error: abort|continue

    <operation>
    when <condition> {
      <operation>
    }
    rules first|all {
      rule <quoted-name> when <condition> {
        <operation>
      }
    }
  }
}
```

The V1 media operations are:

```text
container mkv
transcode video to hevc [using profile <quoted-name>]
transcode audio to aac|opus|eac3|ac3|flac|alac [where <track-filter>]
keep audio|subtitle|attachment [where <track-filter>]
remove audio|subtitle|attachment [where <track-filter>]
order tracks [<track-target>, ...]
defaults audio|subtitle first|best|none|preserve
extract audio [where <track-filter>]
verify artifact
score video { <lines> }
```

`verify artifact` needs a phase of its own. A policy that has it in one phase with
another media step is refused
([ADR 0047](../adr/0047-policy-verification-is-a-durable-read-only-phase.md)).

`score video` compares a converted file with its original. Its block has one of these on each line:

```text
require <scorer>.<measure> >= <number>
require <scorer>.<measure> <= <number>
record <scorer>
on_low: review|report
```

At least one `require` or `record` is needed. The step needs a phase of its own, and no later phase can
change the file. A missed limit does not fail the run; with `on_low: review`, the default, the file does
not replace its original until the user accepts it ([ADR 0189](../adr/0189-scorers-are-workers.md)).

AC-3 (`ac3`) accepts known mono, stereo and 5.1 source layouts for ordinary
transcodes, at 96/192/576 kbps respectively; unsupported or unknown layouts
(including ordinary 7.1) fail before output creation. Explicit synthesis may
downmix 7.1 to 5.1 while retaining originals and a non-default companion.
Six-channel AC-3 output uses 5.1(side). Audio encoder availability is checked
per requested operation; deploy new binaries before policies naming ac3.
See [ADR 0113](../adr/0113-ac3-audio-constraints.md).

FLAC (`flac`) uses fixed compression level 5 without a lossy bitrate. Ordinary
archival conversion preserves known signed integer 16/24-bit precision, source
rate and exact mono/stereo/5.1/5.1(side)/7.1 layout within the codec bounds.
Explicit synthesis remains a strict downmix with a retained original and
non-default companion. Missing encoder or unsupported/missing facts fail before
output creation. See [FLAC archival audio](flac-archival-audio.md) for bounds,
verification and the existing protocol-5 deployment requirements.


The V1 condition and track-filter vocabulary is intentionally finite:

```text
<condition> =
    video.codec == <token>
  | media.container == <token>
  | media.duration_millis <op> <number>
  | video.width <op> <number>
  | video.height <op> <number>
  | video.bitrate <op> <number>
  | video.stream_bitrate <op> <number>
  | video.bits_per_pixel <op> <number>
  | video.frame_rate <op> <number>
  | video.bit_depth <op> <number>
  | video.interlaced == true|false
  | video.interlaced
  | video.hdr == "none"|"hdr10"|"hlg"|"dolby_vision"
  | video.hdr
  | exists audio|subtitle
  | exists audio|subtitle where <track-filter>
  | count audio|subtitle <op> <number>
  | not <condition>
  | <condition> and <condition>
  | <condition> or <condition>

<track-filter> =
    language == <quoted-token>
  | language in [<quoted-token>, ...]
  | codec in [<quoted-token>, ...]
  | channels <op> <number>
  | commentary
  | forced
  | default
  | font
  | title contains <quoted-string>
  | not <track-filter>
  | <track-filter> and <track-filter>
  | <track-filter> or <track-filter>

<op> = == | != | < | <= | > | >=
```

Condition numbers may be decimals (`0.05`, `29.97`) with up to ten digits before the point and
nine after it. They are compared exactly: a file at 30000/1001 frames per second (29.97003) does not
equal `29.97`, so test a range such as `video.frame_rate > 29.9 and video.frame_rate < 30`.
`video.bitrate` is the bitrate of the whole file and
`video.stream_bitrate` that of the first video stream. HDR10+ is reported as `hdr10`.

Interlacing and the frame rate are what the file states, which can be wrong for film on DVD. A rule
that compares a fact VOOM does not know blocks the file, and the reason names the fact. A fact
without a comparison never blocks: `video.hdr` and `video.interlaced` are true when the file is
known to have that property, and any other fact when it is known. For a file scanned earlier,
`video.hdr` is therefore false even if the file is HDR; `video.hdr != "none"` blocks it. Files scanned
before these facts existed need one rescan, except for the bit depth and frame rate, which earlier
scans already recorded. See [ADR 0164](../adr/0164-video-stream-facts.md).

In `exists ... where`, the filter runs to the end of the condition, so it cannot be combined with
other conditions. Use nested `when` blocks for that. A file is blocked if no track matches but a fact
needed to answer the filter is missing for one of them.

This removes other languages only from files that have English audio. Files without it keep all
their audio:

```text
when exists audio where language in ["eng"] and not commentary {
  keep audio where language in ["eng"]
}
```

`not commentary` keeps the original audio of a foreign film whose only English track is a
commentary. Audio without a language counts as `und` and is removed when English exists; use
`["eng", "und"]` in the `keep` line to retain it.

A track is a commentary if the file marks it as one or its title contains "commentary", in any case.
See [ADR 0166](../adr/0166-filtered-exists-and-titled-commentary.md).

#### Quoted track-filter strings

The `<quoted-string>` in `title contains <quoted-string>` uses ASCII double
quotes as delimiters. While locating the closing delimiter, a backslash causes
the scanner to consume the next Unicode scalar value as content. The backslash
and scalar are retained exactly; the compiler does not decode or normalize
escape pairs. The quoted value must consume the complete filter leaf. A missing
closing delimiter, including a terminal backslash that consumes the only
remaining quote, is invalid.

Compiled-policy schema V2 preserves the historical lowering contract: after
the complete lexeme is validated, lowering removes its opening delimiter and
the maximal trailing run of double quotes. The run always contains the closing
delimiter. When an escaped quote is adjacent to that delimiter, the escaped
quote is also removed and its preceding backslash remains. For example:

```text
title contains "\"Quoted\" middle"  -> value: \"Quoted\" middle
title contains "Path\\Name"          -> value: Path\\Name
title contains "Director \"Cut\""    -> value: Director \"Cut\
title contains "Path\\"              -> value: Path\\
title contains "Caf\é"               -> value: Caf\é
```

These source spellings and values are versioned behavior: the exact source
bytes determine `source_hash`, so a compiler must not reinterpret them in
place. The quoted-token forms used by `language` and `codec` are narrower and
do not accept backslashes.

#### Track-filter language semantics

The `language` track-filter forms (`language == <token>`, `language in [...]`)
evaluate against a stream's language tag with these rules (ADR 0021):

- **Untagged tracks match as `und`.** A stream with no language tag is treated as
  the ISO 639-2 undetermined code `und`. It is never a planning block. So
  `keep audio where language in ["eng"]` excludes an untagged stream (it is `und`,
  not `eng`) without blocking the file, and `keep audio where language in ["und"]`
  (or `language == "und"`) explicitly keeps untagged tracks. A file with untagged
  tracks under a language filter also carries a per-file `Warning` diagnostic
  (`untagged_track_language_defaulted`) so the `und` defaulting is visible.
- **A `keep audio` that matches zero tracks is a per-file failure, never empty
  audio.** If a source has audio but no audio track matches the `keep` filter, the
  file fails individually (opening a `terminal_failure` issue and skipping the
  file); the operation never produces an audio-less artifact. Other files in the
  same operation proceed. `keep subtitle` that matches zero is allowed — a
  subtitle-less file is a valid outcome.

#### Incomplete source files

A media file can stop before the end its own container declares, for example
after an interrupted copy. FFmpeg and mkvmerge both read such a file to its early
end and exit 0, so voom checks for itself:

- **An incomplete file is a per-file failure.** The video, audio, extraction and
  remux steps check their input before they run the tool, and `verify artifact`
  checks the file it verifies. The step fails with the permanent `MALFORMED_MEDIA`
  class (ADR 0024) and a reason that gives the declared and actual sizes. Nothing
  derived from the file is delivered. Other files follow the phase's `on_error`
  setting.
- **Sizes in bytes are compared, not durations.** The declared end is the end of
  the Matroska/WebM Segment, of an MP4/QuickTime `mdat`, `moov` or `moof` box, or
  of an AVI RIFF chunk. Tracks of different lengths therefore never matter.
- **A file that declares no usable length passes.** This covers MPEG-TS and other
  formats that record no total length, a Matroska file of unknown size, and
  a file whose structure cannot be parsed. An AVI over 1 GiB or a fragmented MP4
  that is cut exactly between two chunks also passes, because each remaining chunk
  is complete. Bytes after the declared end are accepted.
- **Scan does not check.** A file that fails its probe is left out of planning
  without its reason, so the check belongs to the steps that record one. A policy
  with no media step and no `verify artifact` for a file does not check it.

Named video profiles are policy references to durable quality/encode settings,
not free-form FFmpeg argument strings. A V1 profile can select encoder family,
CRF, preset, tune, profile, level, pixel format, max width, max height, and
copy/transcode behavior for compatible source tracks. The compiler must reject
unknown profile names, unsupported codecs, malformed filters, and operation
combinations that the current worker set cannot execute.

#### Grammar amendment V1.1 — E-AC-3 audio target (2026-07-02, ADR 0020)

The `transcode audio` operation accepts a third target codec, `eac3`
(E-AC-3 / Dolby Digital Plus), so the grammar production is:

```text
transcode audio to aac|opus|eac3|ac3|flac|alac [where <track-filter>]
```

This is additive: `aac` and `opus` are unchanged, and no other production is
affected. `eac3` maps to ffmpeg's native `eac3` encoder. Lossy audio transcodes emit a
deterministic per-stream bitrate derived from the request's audio `profile` (a
named quality profile; `default` is the only profile defined so far) scaled by
the source stream's channel count, so a 5.1 (6-channel) source is encoded at a
surround-appropriate bitrate and its channel count is preserved and verified in
the output-probe path. See ADR 0020 for the per-channel bitrate table and the
rationale.

#### Grammar amendment V1.1 — Filter-addressed track defaults and ordering (2026-07-02, ADR 0023)

Track defaults and ordering can address an *individual* filter-selected track,
not just a kind group. Two additive productions; every existing form is
unchanged:

```text
defaults audio|subtitle where <track-filter>
order tracks [<target-list>] where <track-filter>
```

- `defaults … where <filter>` makes the single track the filter selects the
  default for its kind group (clearing the group's other defaults). It is
  orthogonal to ordering — "default" and "first" are set independently.
- `order tracks … where <filter>` pins the single track the filter selects to
  the head of the track order, ahead of the existing group order. The optional
  `<target-list>` retains its group-ordering meaning for the remaining tracks.

The forced flag is also addressable at the worker boundary, but its DSL surface
(a `forced … where` production and compiled `SetForced` operation) is
**deferred**. ADR 0023 delivers forced only at the wire
(`RemuxSelection.forced_streams` / `clear_forced_streams`) and mkvmerge worker
(`--forced-display-flag id:1|0`) layer for now. Dispatch uses those fields to
preserve forced dispositions from the pinned source snapshot; policy-driven
forced mutations remain unpublished.

The `defaults … where` and `order tracks … where` filters **must select exactly
one track at plan time**; zero or many matches fail the file with a plan-time
diagnostic. This is enforced by the planner, not the compiler: the compiler
never sees the media's streams, so it validates only the *shape* of these forms;
only the planner, resolving the filter against snapshot facts, can count
matches. This is additive: the strategy form of `defaults` and the group form of
`order tracks` are unchanged, and the compiled `SetDefaults` / `ReorderTracks`
gain optional filter fields (absent ⇒ existing meaning). See ADR 0023 for the
schema, resolved per-file payload identity, wire
(`RemuxSelection.head_streams` / `forced_streams` /
`clear_forced_streams`), and mkvmerge (`--forced-display-flag`, head-pinned
`--track-order`) contracts. The deferred forced DSL remains separate.

Filter facts fail closed when a required structured value is missing or
malformed, including beneath negation. An absent language tag remains the
published `und` value, but a present non-string language is malformed. Source
order is ascending provider stream index, which must be unique within a
snapshot; duplicate indexes block as insufficient facts. Planning,
control-plane selection, worker argument construction, and output inspection
do not derive order from snapshot-array or request-vector serialization order.

Defaults actions reduce per target before dispatch. A single explicit resolved
selection discards strategy actions for that target regardless of source
position. Multiple explicit selections for one target block the file as an
unsupported policy shape. The control plane repeats this reduction when
validating the typed payload, which pins explicit-over-`best` precedence for
language-ranked selection without trusting planner serialization. If there is
no explicit selection, a `best` action combined with any other strategy action
for one target also blocks; source order never decides how a resolved winner
composes with another strategy. Multiple legacy strategy actions without
`best` retain their existing ordered behavior.

An unshadowed `defaults audio|subtitle best` ranks retained target-kind streams
by `config.languages` position, then ascending provider stream index. With a
non-empty preference list, planning validates the language fact of every
retained candidate before ranking. Missing languages rank as `und` and emit the
per-file `UntaggedTrackLanguageDefaulted` warning; any present non-string
language blocks the file even if another candidate would win. If no configured
language matches, the first retained source stream wins. An empty preference
list also selects the first retained source stream without reading language
facts or emitting that warning. Shadowed `best` actions likewise do not read
language facts. With no retained stream of the target kind, no default action
is emitted.

Planning carries a `best` winner in `selected_snapshot_stream_id`; execution
validates that identity and never reruns ranking. At the typed-payload boundary,
`preserve` plus a selected ID is the compiler's resolved explicit-filter shape,
while `best` plus a selected ID is the resolved ranked-selection shape. A
selected ID on `first` or `none`, or an unresolved `best`, is invalid.

#### Grammar amendment V1.1 — Audio track synthesis / downmix (2026-07-02, ADR 0026)

Audio can be *added* as a new track derived from an existing one, not only
re-encoded in place. One additive production; every existing form is unchanged:

```text
synthesize audio from <track-filter> { codec aac|opus|eac3|ac3|flac|alac  channels <number> }
```

- The `from <track-filter>` clause selects the **source** audio stream(s); the
  block body sets the companion's target `codec` and `channels`. For the common
  "5.1 + stereo" layout, `synthesize audio from codec in ["eac3"]
  { codec aac  channels 2 }` adds a stereo AAC companion beside the existing
  E-AC-3 5.1 track. One companion is added per selected source stream that has no matching track
  yet. When no
  audio stream matches, there is nothing to add: the operation is a no-op for
  that file, without an error, and later phases still run. Facts that are missing
  or malformed, so that the match cannot be decided, still block the file.
- A track matches with the target codec and channel count and the source's
  language and commentary role. Within one step it stands for one source, so two
  sources need two such tracks. The step then has no work in a second run, unless
  another step converts the added track to another codec, or adds a track that
  this step also selects (ADR 0178).
- Unlike `transcode audio` (which **replaces** matched streams), `synthesize`
  **adds** a stream: the source track is preserved and the downmixed companion
  is placed directly after the last source audio track. Other streams keep their
  order, with attachments last. `channels` is a positive integer (typically `2` for stereo, `1`
  for mono); it must be **fewer** than the source stream's channel count (a
  downmix), else the file is blocked at plan time.
- The compiler validates only the *shape* (codec ∈ {aac, opus, eac3, ac3, flac, alac}, positive
  integer channels, valid source filter). Filter resolution to a concrete source
  stream and the downmix-direction check are planner concerns, resolved against
  snapshot facts.
- This rides the existing `transcode_audio` operation kind end-to-end via an
  add-track mode on the plan payload and worker request; no new
  `OperationKind` and no worker-capability vocabulary change. The ffmpeg worker
  emits `-ac <number>` for the added stream and its verifier allows the
  target channel count for synthesized streams while still enforcing channel
  preservation for `transcode audio`. The synthesized stream is registered as a
  new snapshot audio stream whose lineage parent is the source stream. See
  ADR 0026 for the payload/wire fields, verifier rules, and the ownership split.

Example scheduling policy shape:

```text
schedule "home-library-default" {
  priority newest_first
  prefer local_gpu_for transcode_video
  copy_window "00:00-08:00"
  large_jobs night_only
  cloud_egress_budget "5 USD/day"
  pause_when node.health == degraded
}
```

The policy language will use a block-oriented text format that can be parsed,
formatted, diffed, and validated without executing worker code. Its required
property is that policies compile to a typed phase DAG with explicit operations,
dependencies, guards, inputs, outputs, and safety gates.

## Durable Identity Model

Durable identity is a core product feature. A path is not an identity. A content
hash is not an identity. A storage-provider key is not an identity. These values
are evidence and locations attached to durable records.

### Identity Layers

The model has four primary layers:

- `MediaWork`: the logical title or recording. External IDs such as TVDB, TMDB,
  IMDB, AniDB, Radarr, Sonarr, or user-created catalog IDs usually attach here.
- `MediaVariant`: a retained user-meaningful version of a work. Variants cover
  release/editorial differences and service-quality differences: theatrical,
  director's cut, remaster, HD, 4K, mobile, commentary, open matte, broadcast,
  unknown, or custom labels.
- `AssetBundle`: the user-facing bundle for a media variant. It groups primary
  media, sidecars, generated assets, and metadata that should move through
  organization and reporting together.
- `FileAsset`: a managed file lineage. It receives a stable UID when first
  ingested and keeps that UID through rename, move, remux, transcode, archive,
  restore, and storage-provider migration.
- `FileVersion`: an immutable byte revision under a file asset. A transcode,
  remux, restore, or other content-changing operation creates a new version
  under the same file asset unless policy explicitly creates a new asset.

`FileLocation` records where a version lives or lived. One file version can have
multiple locations: library primary path, staging path, shared mount path,
object-store key, backup location, remote cache, or historical path.

### Ingest Behavior

On first ingest, the system computes a content hash after file-stability rules
pass. Every newly discovered filesystem object gets a new `FileAsset` by
default, unless it resolves to the same physical-object identity as an
existing tracked `FileLocation` (in which case it is recorded as an
additional `FileLocation` on the existing `FileVersion` — see
`Ingest Identity Invariants`). For an object that is not an alias, the
hash, path rules, external metadata, and existing evidence produce
`IdentityEvidence` describing how the new asset relates to what is already
known, not a decision to merge identity. For each newly discovered
independent object, the control plane creates:

- a `FileAsset` UID
- an initial `FileVersion`
- an active `FileLocation`
- provisional `MediaWork` and `MediaVariant` links when needed
- identity evidence explaining how those links were chosen

The hash helps match known content and detect exact duplicates, but it does not
become the durable identity. Policy actions can change bytes while preserving
the file asset UID.

### Ingest Identity Invariants

- Each newly discovered filesystem object is treated as an independent
  copy by default and receives its own `FileAsset` UID. Ingest never
  merges two distinct independent copies into one `FileAsset`.
- A newly discovered path is recorded as an additional `FileLocation` on
  an existing `FileVersion` only when ingest can prove immutable
  physical-object identity, not merely a matching reusable name. For
  local filesystems, that proof requires a stable file identity that
  survives delete/recreate (a generation-stamped file ID or the
  equivalent for the filesystem in use), current liveness of the
  previously tracked location, and hash and size validation against the
  recorded `FileVersion`; a matching `(device, inode)` alone is not
  sufficient because inode numbers are reused after delete/recreate. For
  object stores, that proof requires the bucket and key plus an
  immutable provider generation or version ID (for example an S3 version
  ID or a GCS generation number) that names the specific object
  generation rather than its current contents. A matching key without
  immutable-generation proof becomes a new `FileAsset`; the key match is
  recorded as `IdentityEvidence` (`path_rule_match` or
  `external_id_match` as appropriate) but does not attach a new
  `FileVersion` to an existing `FileAsset`, because object-store keys
  are reusable after overwrite or delete/recreate and a key match alone
  cannot prove the bytes belong to the existing lineage. A
  content-addressed ETag or hash match proves byte equality, not object
  identity — delete/recreate with identical bytes can produce the same
  value across distinct objects — and is recorded as `IdentityEvidence`
  (`hash_match`) rather than alias proof. The only path that adds a new
  `FileVersion` to an existing `FileAsset` is a control-plane-authorized
  lineage operation that produces new bytes from a prior `FileVersion`
  of the same asset — for example transcode, remux, or a restore that yields
  content-different output. Operations that preserve bytes (rename,
  move, archive, storage-provider migration, immutable-generation
  alias attachment, and external rename/move reconciliation) operate
  at the `FileLocation` level on an existing `FileVersion` and do not
  create a new `FileVersion`: alias attachment adds a new
  `FileLocation` to the existing `FileVersion`, rename/move
  reconciliation retires one `FileLocation` and records another on the
  same `FileVersion`, and storage-provider migration records the same
  bytes at a new `FileLocation` while keeping the `FileVersion`
  unchanged. A discovered object that cannot prove
  immutable identity against any existing tracked location follows the
  default rule and becomes a new `FileAsset`. Whenever a `FileLocation`
  is recorded as an alias of an existing `FileVersion`, the commit
  safety gate's affected-scope closure must include every `FileLocation`
  of that `FileVersion`, including aliased paths, so destructive work on
  one location cannot bypass a blocking lease held against another
  location of the same bytes.
- Lineage continuity across a `FileAsset` (rename, move, remux, transcode,
  archive, restore, storage-provider migration) is only established through
  a control-plane-authorized operation that produced the new location or bytes
  from a prior `FileVersion` of the same asset. For node-owned storage, its
  owner agent performs any byte or location mutation.
- External rename and move reconciliation is one such control-plane-committed
  catalog operation, but it reconciles durable state to observed reality; it is
  not a destructive commit the system is choosing to initiate.
  When a watcher or rescan discovers a locator that proves the same
  immutable physical-object identity as a specific `FileLocation` on an
  existing `FileVersion`, and that `FileLocation` is no longer live at
  its recorded locator, the control plane commits a rename/move event that
  retires the missing `FileLocation` and records the new one on the same
  `FileAsset` and `FileVersion`. Other `FileLocation`s of the same
  `FileVersion` are unaffected. The `Commit Safety Gate` does not block
  reconciliation: the physical move has already happened outside agent
  authority, and refusing to record it would only leave durable
  state stale. Inside the same commit transaction, blocking leases
  scoped to the retired `FileLocation` are re-anchored to the new
  `FileLocation` — preserving `lease_id`, `issuer`, `acquired_at`,
  `expires_at`, `last_heartbeat_at`, and `blocking_mode` — so the
  protection invariant continues to hold on the moved bytes; an
  `external move re-anchored lease` event is recorded for each, and the
  issuer is notified through the same channel used for other lease
  lifecycle transitions but does not need to re-acquire. An issuer that
  wants to release after the move uses the normal release path; a
  permissioned force-release remains available as an audited override
  that terminates the lease with `force_released` and writes its own
  override event, and forced release does not bypass the safety gate on
  any later destructive commit. Advisory leases scoped to the retired
  location are re-anchored in the same way, as are other per-location
  durable records that logically follow the physical bytes (path-based
  metrics, transfer history, and similar). Accepted `IdentityEvidence`
  records are immutable: pinned `FileVersion` IDs, hashes, and observed
  locations are not rewritten by the reconciliation. The reconciliation
  appends a new evidence record linked to the move event that observes
  the new `FileLocation`, but the original accepted-evidence pin is
  preserved as written. The `Commit Safety Gate`'s evidence
  revalidation continues to evaluate the original pinned facts, so any
  later destructive action that depended on evidence accepted against
  the retired location fails with `stale identity evidence` until the
  evidence is re-collected against the current state and re-accepted by
  policy or user. Append-only event records keep their original
  references, since they are historical facts rather than durable
  per-location state. If immutable identity cannot be proven, ingest
  falls back to the default rule and creates a new `FileAsset`.
- Hash matches, path-rule matches, and external-metadata matches between a
  newly discovered object and an existing asset are recorded as
  `IdentityEvidence` (`hash_match`, `path_rule_match`, `external_id_match`,
  `duplicate_of_asset`, `same_as_asset`). They never collapse identity at
  ingest. Duplicate and same-as evidence is pinned to the specific
  `FileVersion` IDs, observed hashes, and observed locations that produced
  it; evidence does not auto-carry forward to new `FileVersion`s of either
  asset.
- Acting on duplicate or same-as evidence (archive, delete, replace)
  requires an accepted retention policy or explicit user confirmation, and
  produces a control-plane-committed event referencing the evidence used. The
  commit authorization and finalization transactions revalidate that the pinned
  `FileVersion` IDs,
  hashes, and locations the evidence was accepted against still describe
  the current state; if any pinned attribute has changed, the action
  aborts with a stale-identity-evidence error and the evidence must be
  re-collected and re-accepted before retry.
- This spec deliberately does not define a `merge` operation that
  collapses two `FileAsset` lineages into one; introducing merge requires
  a follow-on specification covering its transaction semantics,
  original-history preservation, lease and event-link handling, conflict
  resolution, and rollback behavior. Until then, no policy or user action
  may collapse distinct `FileAsset` UIDs.

### Variant Retention

The default policy is to keep all discovered assets and variants. The system may
identify likely duplicates or variant relationships, but it does not archive or
delete them by default.

Retention policies may later express rules such as:

```text
keep variants ["4k", "hd"]
keep best 1 where work == same and variant == "hd"
archive duplicates where same_work and same_variant and quality < best_quality
require approval for delete when confidence < 0.98
```

This distinction prevents the system from treating a theatrical cut, director's
cut, remaster, HD fallback, and 4K version as disposable duplicates simply
because they share an external movie ID.

### Identity Evidence

Identity evidence is an auditable assertion about a work, variant, asset,
version, or location. It can be produced by users, policies, path rules, hashes,
external applications, external databases, frame matching, audio matching,
subtitle matching, or future plugins.

An evidence record includes:

- target type and target ID
- assertion type
- candidate ID or candidate value
- provider name and version
- confidence score
- provenance payload
- observed timestamp
- superseded timestamp when applicable
- accepted policy ID when a policy acts on it
- accepted user ID when a user confirms it

Example assertions:

- `belongs_to_work`
- `belongs_to_variant`
- `same_as_asset`
- `duplicate_of_asset`
- `preferred_variant`
- `user_label`
- `external_id_match`
- `path_rule_match`
- `hash_match`
- `runtime_similarity_match`
- `frame_fingerprint_match`
- `audio_fingerprint_match`

Identity evidence is reportable. The product should be able to explain why a
file is believed to be a specific movie, why two assets were grouped, why a
variant was retained, why a duplicate was archived, and which plugin or policy
made a useful recommendation.

## Asset Bundle Model

`AssetBundle` is the durable user-facing container for one `MediaVariant`. A
bundle groups the primary media file with the sidecar and generated files that
belong with that variant.

Bundle members include:

- primary video file assets
- external audio assets, such as a commentary track
- external subtitle assets
- poster and fanart assets
- NFO or metadata assets
- trailer assets
- transcript assets
- generated thumbnail or preview assets
- policy reports that should remain attached to the variant

Internal container tracks are recorded in `MediaSnapshot` and `FileVersion`
facts. External files are separate `FileAsset`s linked to the bundle. Both can
help define the variant. For example, a director's commentary may be an internal
audio track in one file or an external audio file in another bundle.

Bundle transactions allow the host to commit or roll back coordinated changes.
For example, renaming a movie may update a primary video, subtitles, poster, and
NFO together. Generating subtitles or transcripts adds new bundle assets with
provenance rather than leaving unmanaged outputs next to the video file.

## External System Model

`ExternalSystem` records durable integrations with applications and storage
providers. Examples include Plex, Jellyfin, Emby, Radarr, Sonarr, Bazarr, S3,
shared filesystems, and future catalog systems.

Each external system records:

- kind and display name
- connection profile and auth reference
- health status
- rate limits and budgets
- visibility model
- path mappings
- linked libraries
- linked media works, variants, bundles, assets, and external IDs
- supported read and write operations

Read-only imports can produce identity evidence, quality facts, issues, and
external links. Writes are durable jobs and must pass safety policy. Examples
include refreshing a Plex library, updating a Radarr tag, notifying Jellyfin
about a moved file, or deleting a remote object.

Path mappings affect both scheduling and artifact resolution. A worker or
external system is eligible for a ticket only when it can safely see the required
artifact location or receive a resolved artifact transfer plan.

## Library Configuration Model

`Library` and `LibraryRoot` records define what a future daemon is allowed to
observe. They are durable operator configuration, not daemon-private state.
The delivered V1 CLI permits an arbitrary supplied path. ADR 0050 replaces that
escape hatch in #421: every target scan names an active owned root and an
optional provider-relative scope. Watcher and scheduled scans likewise read
only enabled roots configured through the CLI/API surface.

A `Library` records:

- stable library ID and display name;
- default policy version and input-set selection rules;
- default quality/scoring profile;
- default scheduling policy and safety policy;
- expected media kind and optional external-system links;
- created/updated timestamps and enabled/disabled state.

A `LibraryRoot` records:

- stable root ID, parent library ID, and owner logical node ID;
- provider kind (`local_filesystem` in the first node-owned implementation);
- node-scoped provider root locator and display locator;
- activation state, current incarnation ID, and root fencing epoch;
- include and exclude globs;
- file extension allowlist for media and sidecar discovery;
- scan mode (`explicit_only`, `manual_recursive`, `watch_enabled`);
- stability/debounce settings a daemon watcher will later consume;
- symlink policy, hidden-file policy, and max traversal depth;
- path-mapping references visible to workers and external systems;
- default output/staging/backup roots when not supplied by a command;
- enabled/disabled state, created/updated timestamps, and last scan session ID.

The owner node agent validates and canonicalizes a local-filesystem root; the
control plane stores its activation evidence but never opens the locator. File
locations identify the root plus a provider-relative locator. Provider
normalization must reject root escape. Scan and policy selection use durable
root/location relationships rather than path-prefix comparison. A daemon may
not watch a root that lacks current owner activation; if the root is disabled,
unavailable, or missing required policy, the daemon records a blocked issue and
does not synthesize defaults. A benign agent restart changes the incarnation ID
but retains the root epoch when provider configuration and validated resolution
identity are unchanged.

The V1 CLI implementation of this model (durable `libraries`/`library_roots`
tables, `voom library`/`voom library root` CRUD, `voom scan --root`, root-scoped
policy input building, and the fail-closed disabled-root refusal) is ADR 0027.
That implementation stores globally canonical paths and applies path-prefix
scoping. ADR 0050 supersedes those identity and scoping choices; #418 replaces
them in a pre-release flag day rather than retaining dual contracts. V1 stores
the remaining field set but applies only `extension_allowlist` and the include/exclude globs
([ADR 0190](../adr/0190-apply-include-and-exclude-patterns.md)) during a scan; stability/debounce and
symlink/hidden-file/max-depth policies are stored for the Sprint 18 watcher.
The disabled-root block remains a fail-closed `BLOCKED` refusal. The library's
default scheduling/safety policy (#281), quality-scoring profile (#285), and
external-system links (#284) are added as columns by their owning issues.

ADR 0050 manual scan sessions bind to one root epoch and owner incarnation ID.
Ordered observation batches are idempotent by session and sequence. `running`
may end as `succeeded`, `failed`, `cancelled`, or `stale`; deadline or owner
heartbeat expiry produces `stale`. Only atomic acceptance of a complete
`succeeded` traversal may retire an unseen location. Hash and probe enrichment
runs independently after observations are durable and binds to the observed
provider-local facts, root epoch, and incarnation ID. Primary media requires a
current hash and media snapshot for policy use; non-probed sidecars require a
current hash plus the classification and bundle evidence for their role.

## Issue Model

`Issue` records a durable condition that should remain visible until resolved,
suppressed, accepted, or converted into planned work.

Issues include:

- unknown identity
- missing subtitle
- duplicate candidate
- policy noncompliance
- health failure
- external sync failure
- artifact unavailable
- variant retention conflict
- untrusted worker
- terminal failure

When a ticket transitions to `failed` terminally — whether because its
`FailureClass` is non-retriable or operator-required, or because its
retry budget is exhausted — the host opens a `terminal_failure` issue
linked to the ticket and its last lease in the same transaction that
records the terminal transition. Severity and priority are both
derived from the failure's category in the taxonomy (see Error
Handling And Recovery → Failure taxonomy): operator-required and
non-retriable failures default to higher severity and priority than a
retriable failure that simply exhausted its retries. Exactly one
`terminal_failure` issue is opened per terminal transition: the
ticket state machine treats `failed` as terminal, so a given ticket
transitions to that state at most once. This is the DLQ analogue:
terminal failures do not silently disappear into the event log.

Issues have both severity and priority:

```text
severity: critical | high | medium | low | info
priority: urgent | high | normal | low | someday
priority_source: system | user | policy | external
priority_reason: text
```

Severity describes impact. Priority describes when to act. A health failure can
default to high severity and high priority. A duplicate candidate consuming
large storage on a nearly full disk can be high priority even if the media is
still playable. Users and policies can override priority.

Noncompliance should create or update an issue even when a plan can be created
automatically. Its status becomes `planned` when an execution plan exists,
`open` when user or policy input is needed, and `resolved` when the desired
state is reached.

## Quality Scoring Model

`QualityScoringProfile` defines what "better" means for a library or policy.
The control plane supports multiple named profiles. Each library chooses a
default profile.

Example profiles:

- `balanced-home`
- `small-direct-play`
- `preserve-source`
- `anime-subtitle-focused`
- `4k-plus-hd-fallback`

`QualityScore` can attach to a `MediaVariant`, `AssetBundle`, `FileAsset`, or
`FileVersion`. It records:

- profile ID and version
- provider name and version
- target type and target ID
- total score
- dimension scores
- provenance
- observed timestamp

Dimensions can include resolution, codec, HDR, audio layout, language match,
subtitle coverage, source quality, bitrate efficiency, file size, health
status, identity confidence, external custom-format scores, and user
preference.

Retention policies should reference named scoring profiles rather than a single
global score. This allows one library to prefer small direct-play files while
another preserves source quality.

## Runtime Use Lease Model

`AssetUseLease` records active use of an asset, bundle, version, or location.
Use leases may be advisory or blocking.

Lease kinds include:

- playback
- scan
- copy
- manual lock
- external lock
- worker operation

Playback leases block delete, archive, replace, and move commits by default.
Manual blocking locks override automation. Advisory leases influence scheduler
score but do not make work impossible. Expired leases are cleaned up by the
control plane.

External systems can create use leases from playback or scan activity. For
example, Plex or Jellyfin activity can protect an asset from replacement while a
user is watching it.

### Lease Fields

- `lease_id`, `kind` (playback, scan, copy, manual lock, external lock,
  worker operation)
- `scope`: target type and target ID (asset, bundle, version, or location)
- `issuer`: user, control plane subsystem, worker, or named external system
- `blocking_mode`: advisory or blocking
- `acquired_at`, `expires_at`, `last_heartbeat_at`
- `clock_source`: the monotonic-plus-wall clock the control plane uses to
  evaluate freshness (named explicitly so external issuers cannot supply a
  drifting clock)
- `release_reason` when terminated (released, expired, issuer_lost,
  superseded, force_released)

### Lease Lifecycle

- Automated, external, and worker-issued leases have a finite TTL. A
  lease without renewal is treated as expired at `expires_at` evaluated
  against the control-plane clock.
- Long-running issuers (playback, worker operations) renew with a heartbeat
  on a cadence shorter than the TTL. A missed heartbeat past `expires_at`
  is lease expiry, regardless of what the issuer believes.
- A lease transitions to `issuer_lost` only after heartbeat timeout past
  `expires_at` confirms the issuer is gone. A transient process disconnect,
  dropped network, or paused client is not by itself issuer loss; the lease
  continues to block until its TTL elapses without renewal. An issuer that
  wants to release early sends an authenticated explicit release, which
  terminates the lease with `release_reason = released`. Stale external
  locks are bounded by the same TTL as internal leases; external systems
  that want a longer hold must keep renewing.
- Manual maintenance locks (CLI or web UI) are explicit-release. They do
  not expire on TTL alone, because they encode a user's deliberate intent
  to hold the scope. They release only by explicit user release,
  permissioned force-release with a recorded reason, or stale-owner
  recovery that confirms the issuing user or process is gone; an
  external rename or move re-anchors the lock to the new `FileLocation`
  rather than releasing it (see `Ingest Identity Invariants`).
  Long-lived manual locks stay visible in the lease inventory until
  released, with age surfaced so operators can spot forgotten holds.
- A lease in any terminal state — regardless of its `release_reason`
  (`released`, `expired`, `issuer_lost`, `superseded`, or
  `force_released`) — stops blocking work immediately. Cleanup is
  bookkeeping; it never grants safety on its own.

### Commit Safety Gate

ADR 0050 preserves the gate's control-plane authority but replaces co-located
filesystem mutation for node-owned roots:

1. The control plane records a `pending` idempotent intent that binds the live
   workflow lease, operation generation, logical owner, incarnation ID,
   root/location epochs, source/staged/target facts, lineage closure, and safety
   evidence.
2. The owner agent revalidates local facts and durably journals `not_started`.
   It performs no mutation if the journal cannot sync.
3. Authorization atomically recomputes the closure, revalidates safety, lease,
   incarnation, and epochs, transitions `pending` to `authorized`, and
   activates the fence before returning permission.
4. Before touching bytes, the agent durably advances its receipt to `applying`.
   It performs the filesystem action, records `applied` or `outcome_unknown`,
   and reports post-mutation facts.
5. The control plane verifies the receipt and target facts, then records
   catalog state and `completed`. Lost responses, crashes, or lease expiry after
   authorization enter `recovery_required`; the fence remains blocking.

The intent reuses the existing transitions `pending -> authorized | aborted`,
`authorized -> completed | recovery_required`, and `recovery_required ->
completed | aborted`. `completed` and `aborted` are terminal; a retry uses a
successor generation. Once authorized, `not_started` alone is not permission to
abort: the owner must serialize against any in-flight handler and durably
cancel the generation, or recovery must otherwise prove it cannot still apply.
During healthy execution, the workflow heartbeat and its operation claims cover
dispatch, validation, verification, commit, and terminal lease transition.
Genuine expiry remains fail-closed and cannot resurrect a lease or claim.

Conforming amendment (issue #422, ADR 0074): for the fenced staged
artifact-commit intent, step 2's separate `not_started` journal receipt is
collapsed into receipt absence — the durable `applying` report is the sole
mutation gate, so no distinct pre-mutation receipt exists to produce or
classify. Recovery treats a receipt-less authorized intent as safe to
abort; a target-absent supplemental re-observation is positive not-applied
evidence resolving an ambiguous outcome, while `mismatched` or unresolved
`outcome_unknown` stays operator-required.

The following co-located gate details describe the implementation before #422.
They remain the safety baseline, but references to one host transaction opening
or mutating paths are superseded by the fenced control-plane/owner-agent
protocol above:

- Delete, archive, replace, and move commits perform their lease check
  inside the host-side transaction that records the commit. The check
  evaluates lease freshness against the control-plane clock immediately
  before any irreversible filesystem mutation.
- The affected scope for a destructive commit is the full closure of
  identifiers it touches: the target `FileAsset`, the affected
  `FileVersion`(s), every `FileLocation` of those `FileVersion`(s) —
  including hardlinks, bind-mount paths, shared-mount paths, object-store
  aliases, and any other path the host can resolve to the same physical
  object — the `AssetBundle` the asset belongs to, and any other
  locations being written, moved, or removed. The gate checks every
  blocking lease attached to any scope in that closure (asset, bundle,
  version, or location), not just the commit target, so a playback lease
  taken on one location or `FileVersion` cannot be bypassed by
  destructive work on an aliased location or sibling scope of the same
  bytes.
- When a destructive commit is acting on identity evidence (for example,
  archive, delete, or replace based on accepted `duplicate_of_asset` or
  `same_as_asset` evidence), the gate also revalidates the pinned
  `FileVersion` IDs, observed hashes, and observed locations from the
  accepted evidence inside the same transaction. If any pinned attribute
  has changed since acceptance, the gate aborts the commit with a
  stale-identity-evidence error and the evidence must be re-collected
  and re-accepted before retry.
- The host serializes destructive commits against both blocking-lease
  acquisition and `FileLocation`/`FileVersion` mutations on the affected
  scope. While a commit is in progress, new blocking leases on the scope
  are rejected or held until the commit resolves, and new `FileLocation`s
  that alias discovery would attach to an in-scope `FileVersion` are
  likewise blocked or held; while a fresh blocking lease exists on the
  scope, destructive commits on that scope wait or fail. Immediately
  before the irreversible filesystem mutation, the host recomputes the
  affected-scope closure under the same isolation — picking up any
  `FileLocation`s that have been attached as aliases of in-scope
  `FileVersion`s since the initial gate check — and re-evaluates blocking
  leases against the recomputed closure. The commit aborts if a fresh
  blocking lease has appeared on any member of the recomputed closure or
  if the closure itself has grown to include a location with an existing
  blocking lease.
- Closure resolution is fail-closed. If the host cannot fully resolve
  the affected scope — an alias provider is unreachable, a shared or
  remote mount is unavailable, a path-mapping translation fails, an
  object-store identity probe times out, or any other in-scope identity
  check is incomplete — the commit aborts with a `closure resolution
  incomplete` safety-gate error rather than proceeding on a partial
  view. Operators who need to commit despite incomplete resolution use a
  separately audited, permissioned force path that records its own
  override event and reason.
- A lease in any terminal state (any non-null `release_reason`) does
  not block the commit, even if cleanup has not yet run. A TTL-bound
  lease whose `expires_at` has passed without a renewing heartbeat is
  treated as expired and does not block. Manual maintenance locks are
  not TTL-bound; they continue to block until they reach a terminal
  state through one of the release paths defined under
  `Lease Lifecycle`.
- A blocking lease that is still fresh at the gate fails the commit with
  the existing "blocked by active use lease" error. Advisory leases never
  fail the gate.
- The gate result, the affected scope closure, and the lease IDs the gate
  considered are written as part of the commit's event record, so audit
  can later prove which leases were evaluated against which clock value
  and across which scopes.

## Primary Workflow

A library change follows one common lifecycle:

```text
Library watcher or CLI scan
  -> ScanLibrary job
  -> ProbeFile / HashFile jobs
  -> MediaWork / MediaVariant / AssetBundle / FileAsset records updated
  -> FileVersion / FileLocation records updated
  -> IdentityEvidence recorded
  -> QualityScore and Issue records updated when applicable
  -> MediaSnapshot stored
  -> EvaluatePolicy job
  -> ComplianceReport + ExecutionPlan
  -> tickets become ready as dependencies unlock
  -> scheduler leases tickets to workers
  -> owner agent supervises workers that produce staged artifacts and results
  -> owner agent verifies bytes; control plane records facts and advances plan
  -> control plane fences commit; owner agent mutates; control plane finalizes
```

For a multi-phase policy like "containerize to MKV, transcode to x265, strip
non-English audio, verify," the planner emits a full DAG upfront. The scheduler
uses that DAG for resource lookahead and dynamically leases ready work.

Phase boundaries are revalidation points. The system checks whether produced
artifacts still satisfy assumptions such as track IDs, codecs, duration, file
size, checksums, and health-check results. If assumptions changed, bounded
replanning updates downstream tickets while preserving the audit trail.

Plans, tickets, artifacts, and events reference stable IDs. Path strings and
content hashes may appear in payloads, but they are never the only link between
state records. For node-owned storage, path strings are replaced at distributed
boundaries by storage-root and provider-relative-location references.

## Synthetic Provider Suite

Synthetic providers are first-class provider packages. They validate the
architecture before real media tools are introduced and remain part of the
ongoing test suite.

Required synthetic providers for the full architecture include the
Sprint 2 canonical provider set plus later expansion candidates.
Sprint 2 specifically owns eleven fake providers:

- `fake-scanner`: emits deterministic file discovery scenarios.
- `fake-prober`: returns canned media snapshots.
- `fake-transcoder`: simulates duration, progress, output size, codec changes,
  and failures.
- `fake-remuxer`: simulates container and track mutations.
- `fake-backup-store`: simulates local and object-store backup behavior.
- `fake-health-checker`: returns pass, fail, and degraded results.
- `fake-identity-provider`: simulates path, external ID, runtime, and duplicate
  evidence.
- `fake-external-system`: simulates Plex/Jellyfin/Radarr/Sonarr-style reads,
  writes, path mappings, rate limits, and refresh failures.
- `fake-quality-scorer`: emits named-profile quality scores.
- `fake-issue-provider`: emits durable issues with severity and priority.
- `fake-use-lease-provider`: simulates playback, external scans, and manual
  locks.
- `chaos-worker`: crashes, stalls, corrupts output, misses heartbeats, returns
  malformed results, and exceeds deadlines.
- `benchmark-worker`: measures scheduler throughput without media tools.

Later fake-provider expansion may add `fake-object-store` for
upload/download, egress cost, latency, and corruption, and
`fake-transcriber` for transcript/subtitle simulation. They are not
Sprint 2 deliverables.

These providers are not test doubles hidden inside unit tests. They are normal
workers that speak the real protocol and can be used by CLI, daemon, API, web
UI, integration tests, benchmarks, and demos.

## Data Storage

The default database is SQLite on disk. Tests use in-memory SQLite with the same
migrations and repository code.

Initial storage areas:

- `libraries`
- `library_roots`
- `media_works`
- `media_variants`
- `asset_bundles`
- `asset_bundle_members`
- `file_assets`
- `file_versions`
- `file_locations`
- `identity_evidence`
- `external_systems`
- `external_system_links`
- `external_path_mappings`
- `issues`
- `issue_links`
- `quality_scoring_profiles`
- `quality_scores`
- `asset_use_leases`
- `media_snapshots`
- `policies`
- `compiled_policies`
- `compliance_reports`
- `execution_plans`
- `tickets`
- `ticket_dependencies`
- `leases`
- `workers`
- `worker_capabilities`
- `worker_grants`
- `artifact_handles`
- `artifact_locations`
- `artifact_lineage`
- `events`
- `approvals`
- `backups`
- `scheduling_policies`
- `safety_policies`
- `retention_policies`
- `external_system_policies`
- `issue_policies`

The schema must support crash recovery, stale lease detection, event retention,
plan auditability, durable identity history, evidence reporting, and idempotent
ticket execution. It must also support bundle-level transactions,
external-system sync history, issue lifecycle, quality-score provenance, and
runtime use leases.

SQLite serializes concurrent writers through `BEGIN IMMEDIATE`: there
is no `SKIP LOCKED` primitive, and one writer at a time holds the
database write lock. Sprint 1 deliberately does not need a non-
blocking dequeue — there is no scheduler yet, and the single-writer
boundary is sufficient for lease-acquire, lease-release, and
commit-safety-gate transactions. The Postgres deployment profile
already hinted at above is the natural place to migrate the
ticket-dequeue path to `SELECT ... FOR UPDATE SKIP LOCKED`, which lets
multiple scheduler processes claim disjoint ready tickets without
lock-escalation contention. Sprint 9's multi-scheduler reasoning
starts from this fact rather than re-deriving it.

## Error Handling And Recovery

Errors should be classified at the boundary where they occur:

- policy parse error
- policy validation error
- missing capability
- no eligible worker
- artifact unavailable
- artifact checksum mismatch
- blocked by active use lease
- stale identity evidence
- closure resolution incomplete
- external system unavailable
- external system rate limited
- worker timeout
- worker crash
- malformed worker result
- verification failure
- backup failure
- commit failure
- approval required
- priority policy conflict
- user cancellation

Every failure records an event and updates durable state. Retriable failures
remain attached to tickets with attempt count, backoff, and reason. Non-retriable
failures stop the affected plan branch and surface actionable diagnostics.

### Retry policy

Retriable failures are rescheduled by setting the ticket's next-eligible
time to `now + wait(attempt)`, where
`wait(attempt) = random_between(0, min(cap, base * 2^attempt))`. The
distribution is capped-exponential with full jitter; full jitter is
required because tickets that share a lockstep retry schedule retry in
unison and create thundering-herd load spikes on whatever they share a
bottleneck with (worker pool, external system, scheduler). The `base`
and `cap` parameters are owned by scheduling policy (Sprint 9+); the
control-plane core supplies a deterministic-by-injection seam — the
RNG is passed through the same `Clock`-style boundary the identity
model already uses for time, so unit and integration tests remain
fully deterministic across builds.

### Failure taxonomy

Each error category maps to one of three retry classes. The mapping is
normative: it is the source the `FailureClass` enum compiles against,
the input the retry-policy decision uses, and the basis on which a
terminal-failure transition is surfaced as an `Issue` (see Issue
Model). `retriable` says that a new attempt can help; only `worker_crash`
is re-queued automatically, with backoff up to `max_attempts` (ADR 0172);
`non_retriable` transitions the ticket to `failed` immediately and is
not unblocked by re-attempting the same input; `operator_required`
also transitions to `failed`, but the diagnostic names a concrete
operator action that, once taken, makes a fresh attempt viable.

| Failure category               | Class               |
|--------------------------------|---------------------|
| `worker_timeout`               | `retriable`         |
| `worker_crash`                 | `retriable`         |
| `no_eligible_worker`           | `retriable`         |
| `artifact_unavailable`         | `retriable`         |
| `artifact_checksum_mismatch`   | `retriable`         |
| `external_system_unavailable`  | `retriable`         |
| `external_system_rate_limited` | `retriable`         |
| `verification_failure`         | `retriable`         |
| `backup_failure`               | `retriable`         |
| `commit_failure`               | `retriable`         |
| `policy_parse_error`           | `non_retriable`     |
| `policy_validation_error`      | `non_retriable`     |
| `missing_capability`           | `non_retriable`     |
| `malformed_worker_result`      | `non_retriable`     |
| `worker_config_invalid`        | `non_retriable`     |
| `user_cancellation`            | `non_retriable`     |
| `stale_identity_evidence`      | `operator_required` |
| `closure_resolution_incomplete`| `operator_required` |
| `blocked_by_active_use_lease`  | `operator_required` |
| `approval_required`            | `operator_required` |
| `priority_policy_conflict`     | `operator_required` |

A terminally-failed ticket is not allowed to vanish into the event log:
it is the durable analogue of a dead-letter queue. The host opens a
`terminal_failure` issue (see Issue Model) in the same transaction
that records the terminal transition, so the failure stays visible
until an operator or policy resolves, suppresses, or accepts it.

Stale leases are recovered by heartbeat timeout. Partially produced artifacts
are either promoted only after verification or marked abandoned and eligible for
cleanup. Host-owned commit ensures a worker crash does not leave the control
plane believing a final mutation succeeded.

## Observability

The product should expose:

- structured logs
- append-only event log
- job and ticket status
- worker health
- queue depth
- lease age
- retry counts
- throughput by operation type
- artifact transfer time and cost
- scheduling decisions and rejected candidates
- identity evidence history
- asset bundle history
- external-system sync history
- issue severity and priority trends
- quality score changes
- active and expired use leases
- variant retention decisions
- policy compliance trends
- library statistics over time

The web UI, CLI, and API should all be able to inspect why a ticket is waiting,
why a worker was selected, why an artifact placement was chosen, and why a file
asset is linked to a work or variant. It should also explain why an issue has a
given priority, why a quality score changed, and why an operation is blocked by
active use.

## Security And Safety

V1 security focuses on clear local and home-network boundaries:

- worker registration requires authentication
- worker grants are explicit
- artifact access is scoped
- original-file writes are denied by default
- remote artifact URLs are time-limited where supported
- destructive actions require policy permission
- external-system writes require policy permission
- approval gates are available for risky operations
- active blocking use leases prevent risky commit/delete/archive operations
  (see `Commit Safety Gate` under `## Runtime Use Lease Model`)
- every mutation is audited

The pre-daemon safety baseline must be conservative and enforceable from the
CLI. Before any daemon loop can auto-schedule real media mutation, operators must
be able to configure and inspect safety policy fields for:

- which operation kinds the daemon may auto-execute;
- whether backup is required before a mutation;
- whether approval is required before execution or commit;
- which commit modes are allowed (`add_only` before replace/delete/archive);
- what verification level is required before commit;
- whether failed, partial, or recovery-required records block later automation.

The daemon reads these durable safety policies fail-closed. If a policy is
missing, too old, or lacks a field required by an operation, the daemon records a
blocked issue instead of guessing. Destructive replace/delete/archive automation
remains disabled until the safety model for that operation has explicit CLI/API
configuration, tests, and recovery evidence. Sprint 28 hardens and broadens
safety gates; it is not permission for earlier daemon sprints to invent hidden
safety defaults.

Future plugin distribution can add package signing, marketplace trust metadata,
and stricter sandboxing. The worker protocol should not require those features
to be useful.

## CLI Milestone And Daemon Readiness Requirements

Every control-plane capability that can be driven without a background loop must
ship through CLI JSON envelopes before daemon development begins. The daemon must
not become the first interface for creating configuration, mutating durable
control-plane state, approving or recovering work, or explaining why work is
blocked. It may automate existing CLI/API-visible workflows, but it must not
introduce hidden state that an operator cannot create, inspect, and repair from
the CLI.

The Foundation CLI milestone must support:

- initialize config and database;
- register synthetic workers;
- scan with synthetic provider;
- create and list policy documents and versions;
- create and list policy input sets;
- evaluate a policy and show a compliance report;
- create, inspect, and dry-run execution plans;
- run plans with synthetic providers;
- show events;
- show media work, variant, asset, version, location, and identity evidence
  history;
- show asset bundles and sidecar assets;
- show issues with severity, priority, and linked evidence;
- show external systems, path mappings, and sync history;
- show quality scores and active scoring profiles;
- show active use leases and blocked operations;
- show workers, nodes, capabilities, grants, and scheduler decisions;
- show jobs, tickets, leases, and artifacts;
- emit JSON for every command.

The Real Media CLI milestone, complete before any daemon sprint starts, must add:

- real explicit-path scan through bundled out-of-process probe workers;
- staged artifact copy, verification, commit, recovery inspection, and add-only
  result reporting;
- policy-driven real media execution for the fixed V1 operation set:
  video transcode, container remux, track selection/defaults, audio
  transcode/extract, artifact verification, and commit;
- durable named video profile and quality profile management;
- backup worker execution, backup inspection, and backup evidence in reports;
- sidecar ingest and bundle/member inspection for generated and external V1
  asset types;
- manual use-lease acquire/release/force-release commands for operator locks;
- issue list/show/update/resolve commands for policy and terminal-failure
  issues;
- library root and scan configuration CRUD for the roots a future watcher will
  observe, without starting a watcher;
- scheduling policy, safety policy, external-system policy, and path-mapping
  CRUD sufficient for a future daemon to read rather than invent configuration;
- external-system registration, health-check execution, path-mapping CRUD,
  read-only sync execution, and sync report commands; external writes remain
  policy-gated jobs;
- node, worker, artifact, scheduler-decision, job, ticket, lease, event, report,
  bundle, sidecar, backup, issue, policy, profile, and library-root inspection
  with stable IDs and deterministic pagination;
- end-to-end golden fixtures proving an agent can scan, compile/evaluate/plan,
  execute, inspect outputs, preserve backups, inspect sidecars/bundles, and
  recover or explain failures without daemon-owned behavior.

The CLI must be suitable for agent use: deterministic output, stable schemas,
dry-run mode, plan-only mode, idempotency where commands mutate state, stable
pagination, and machine-readable errors. "Complete" is not satisfied by a
repository API alone; each durable state family the daemon will consume must have
an explicit CLI creation or inspection path and golden JSON coverage before the
daemon uses it.

## Daemon MVP Requirements

The daemon MVP must support:

- continuous library monitoring
- file stability/debounce rules
- scan reconciliation
- background scheduling
- issue lifecycle updates
- external-system health and sync jobs
- runtime use lease cleanup
- remote worker heartbeats
- stale lease recovery
- dynamic throttles
- scheduled copy windows
- crash recovery
- event streaming for UI/API clients

Daemon behavior must consume durable state already exposed through the Real
Media CLI milestone: library roots, scan configuration, policies, input sets,
scheduling policy, safety policy, external-system mappings, node/worker grants,
manual locks, issues, artifacts, backups, reports, and recovery records. If a
daemon sprint needs a new durable state family or operator action, that state or
action must first be added to the CLI/API surface or the daemon sprint is not
ready to start.

Daemon auto-execution is bounded by the pre-daemon safety baseline. A daemon may
only schedule operation kinds explicitly allowed by durable safety policy, and it
must treat destructive replace/delete/archive, missing backup requirements,
unmet approval requirements, unresolved recovery-required commits, and stale
policy versions as blocked work rather than as defaults to work around.

## Web UI MVP Requirements

The web UI MVP must show:

- current activity
- queue and ticket state
- plan details
- policy compliance status
- library contents
- file detail with media snapshot
- durable file asset history
- media work and variant views
- asset bundle and sidecar views
- identity evidence and match confidence
- issue board with severity and priority
- external-system sync and path mapping views
- quality score and retention views
- active use lease / playback lock indicators
- worker/node health
- provider capabilities
- artifact locations
- recent events
- library statistics over time

The web UI is an operational console, not the architectural source of truth.
Everything it does should be possible through CLI/API.

## Sprint Roadmap

Use two-week sprints. Each sprint should prove one architectural promise,
leave behind automated tests, and close with explicit documentation.
Future sprint overview entries may name command families before code
exists, but each sprint's own design or closeout spec must finalize the
exact commands before implementation begins.

Every future sprint should use the same shape:

- Goal: one sentence describing the architectural promise.
- Deliverables: three to seven concrete artifacts.
- Explicitly out of scope: named deferrals to later sprints.
- Acceptance criteria: externally visible behavior or durable evidence.
- Verification expectations: command families and evidence categories.
- Closeout documentation: the spec or acceptance matrix that records
  release readiness.

Sprint boundaries are not feature buckets. A sprint is complete only
when its acceptance evidence is present and repeatable.

No daemon sprint may begin until the Real Media CLI milestone is closed. The
closeout evidence for that milestone must prove that every durable configuration
or operator action the daemon will automate has a CLI/API path, stable JSON
contract, tests, and recovery story. If the roadmap discovers another
daemon-consumed state family after Sprint 17, add it to a pre-daemon CLI sprint
rather than letting daemon code become the first implementation.

### Foundation

#### Sprint 0: Spec And Skeleton

Goal: create the Rust workspace and engineering guardrails.

Deliverables:

- Rust workspace.
- Core crate boundaries.
- SQLite migration runner.
- In-memory SQLite test harness.
- CLI shell with JSON output mode.
- Initial REST API skeleton.
- Quality gates: format, lint, type/build, tests.
- Architecture decision records for job/event split and out-of-process workers.

Exit criteria:

- Empty app starts.
- Database initializes on disk and in memory.
- CLI can print version and health JSON.
- CI-equivalent local checks pass.

#### Sprint 1: Durable Control Plane MVP

Goal: implement core durable state without media tooling.

Deliverables:

- job and ticket tables
- leases with stale lease recovery
- worker registry (the `workers` table carries a `kind` column that
  distinguishes local / remote / synthetic; a separate `nodes`
  registry is deferred to Sprint 7)
- artifact catalog
- media work, media variant, file asset, file version, file location, and
  identity evidence tables
- asset bundle, external system, issue, quality score, and use lease tables
- append-only event log
- repository interfaces
- migration tests
- JSON CLI for inspecting jobs, leases, workers, artifacts, identity records,
  and events (a `voom node` inspection command is deferred to Sprint 7
  alongside the `nodes` table; Sprint 1 ships `voom worker` against
  the `workers` table, whose `kind` column distinguishes local /
  remote / synthetic)

Exit criteria:

- Tests can create jobs, lease tickets, expire leases, and recover work.
- Tests can create a file asset, add versions and locations, and report its
  event/evidence history.
- Tests can create a bundle, open and prioritize an issue, record a quality
  score, and block a commit with a use lease.
- Events are recorded for all state transitions.
- In-memory SQLite tests exercise the same repositories as disk mode.

#### Sprint 2: Synthetic Provider Suite MVP

Goal: prove the worker protocol and scheduler with fake providers.

Deliverables:

- versioned HTTP/JSON worker protocol
- durable workflow executor scheduler surface
- fake scanner
- fake prober
- fake transcoder
- fake remuxer
- fake backup store
- fake health checker
- fake identity provider
- fake external system
- fake quality scorer
- fake issue provider
- fake use lease provider
- chaos worker
- benchmark worker
- structured progress stream
- provider conformance tests

Exit criteria:

- A synthetic end-to-end plan runs through the real scheduler.
- Chaos tests cover worker crash, timeout, malformed result, and missed heartbeat.
- Benchmark worker reports scheduler throughput.

Sprint 2 closeout treats the real scheduler surface as the implemented
`WorkflowExecutor` path documented in the Sprint 2 closeout acceptance
plan, not the later standalone supervisor/outbox/incarnation design.

Sprint 0 through Sprint 2 inherit their detailed verification commands
and closeout documentation from existing Sprint 0, Sprint 1, Sprint 2,
and Sprint 2 closeout specs. The future roadmap below uses the
normalized shape expected for Sprint 3 onward.

### Policy And Planning

#### Sprint 3: Policy Domain Model And Snapshot Inputs

- Goal: define policy-domain data structures before introducing a
  parser.
- Deliverables: media snapshot input model, identity-evidence inputs,
  bundle target model, quality profile selection model, issue input
  model, and deterministic fixtures for compliant and noncompliant
  synthetic media.
- Explicitly out of scope: policy text grammar, plan DAG generation,
  CLI plan commands, and synthetic execution.
- Acceptance focus: fixtures can express the policy inputs required by
  the CLI, Web UI, and daemon MVP requirements without depending on a
  parser.
- Verification expectations: policy-model unit tests, fixture
  round-trip tests, documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 3 design and acceptance matrix mapping
  each policy input requirement to a model or fixture.

#### Sprint 4: Policy Parser, Validator, And Compiled Model

- Goal: compile policy text into the Sprint 3 domain model with stable
  diagnostics.
- Deliverables: core media policy grammar, parser, validator, compiled
  policy model, golden valid-policy fixtures, golden invalid-policy
  diagnostics, and schema/version notes for policy files.
- Explicitly out of scope: plan DAG generation, scheduling priority
  execution, CLI run commands, plugin-defined operations, and UI
  editing.
- Acceptance focus: valid policies compile deterministically and invalid
  policies produce stable machine-readable errors.
- Verification expectations: parser/validator unit tests, golden
  diagnostic tests, fixture compatibility tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 4 design and acceptance matrix covering
  grammar scope, diagnostics, and compatibility rules.

#### Sprint 5: Plan DAG Generation And Dry-Run CLI

- Goal: turn compiled policy results into inspectable execution plans.
- Deliverables: plan DAG generation, phase dependency handling,
  scheduling priority metadata, dry-run / plan-only CLI JSON
  inspection command, stable plan schema fixtures, deterministic
  machine-readable CLI errors, and event/state inspection needed to
  debug plan creation.
- Explicitly out of scope: executing plans, compliance report UI,
  real-media providers, daemon scheduling, and remote workers.
- Acceptance focus: noncompliant synthetic inputs produce deterministic
  plan DAG JSON that agent workflows can inspect without running work.
- Verification expectations: plan-generation tests, CLI golden-output
  tests for dry-run and plan-only modes, schema fixture tests,
  documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 5 design and acceptance matrix tying
  CLI plan behavior to stable JSON schemas and error envelopes.

#### Sprint 6: Compliance Reports And Synthetic Policy Execution

- Goal: close the policy milestone by reporting and running synthetic
  policy plans.
- Deliverables: compliance report model, issue creation for
  noncompliance, synthetic plan execution command, compliance report CLI,
  event/state inspection for executed plans, report JSON fixtures, and
  synthetic execution through the Sprint 2 worker path.
- Explicitly out of scope: real media workers, remote execution,
  daemon loops, Web UI reporting, and plugin-defined policy operations.
- Acceptance focus: reports explain compliance/noncompliance, durable
  issues are created, and synthetic policy plans execute through
  `WorkflowExecutor`.
- Verification expectations: report unit tests, issue-creation tests,
  synthetic execution integration tests, CLI golden-output tests,
  documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 6 closeout matrix for policy/report
  behavior, CLI JSON contracts, issue creation, and synthetic execution.

### Remote Scheduling

#### Sprint 7: Node Registry And Authenticated Registration

- Goal: make remote-capable workers and nodes durable, authenticated
  entities.
- Deliverables: `nodes` registry, worker-to-node relationship, node
  heartbeat state, authenticated worker registration, node/worker
  inspection commands, and registration audit events.
- Explicitly out of scope: remote ticket leasing, artifact access plans,
  scheduler scoring, TLS production hardening, and real media workers.
- Acceptance focus: nodes and remote-capable workers register durably
  with inspectable identity and health state.
- ADR 0050 extension: the durable node ID is the stable logical storage owner;
  each authenticated node-agent process has a fresh fenced incarnation ID.
  Root ownership does not move with an incarnation, and the existing
  heartbeat-updated row epoch is not used as that fence.
- Verification expectations: migration/repository tests, registration
  integration tests, CLI/API inspection golden tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 7 design and acceptance matrix covering
  node identity, registration, heartbeat state, and inspection surfaces.

#### Sprint 8: Remote Leases, Heartbeats, Recovery, And Artifact Access Plans

- Goal: execute synthetic work remotely with enough artifact-access
  planning to make remote execution explicit.
- Deliverables: remote worker lease acquisition, remote heartbeat path,
  stale remote lease recovery, remote synthetic worker integration tests,
  artifact handle access plan model, and synthetic artifact-access
  fixtures for remote inputs/outputs.
- Explicitly out of scope: scheduler locality/cost scoring, real remote
  artifact transfer, production object storage, and media workers.
- Acceptance focus: remote synthetic workers execute leased tickets,
  lost workers/nodes recover cleanly, and each remote dispatch records
  how the worker is expected to access artifacts.
- ADR 0050 extension: access plans for local filesystems authorize owner-local
  root/location resolution. They carry no shared-path assumption or cross-node
  transfer mode.
- Verification expectations: remote lease integration tests, stale
  recovery tests, artifact-access fixture tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 8 closeout matrix for remote lease
  lifecycle, recovery, and artifact access planning.

#### Sprint 9: Scheduler Scoring

- Goal: make scheduling decisions explainable across capability, health,
  locality, cost, and concurrency.
- Deliverables: reusable scheduler scoring model, node-level concurrency
  limits, worker-level concurrency limits, locality/cost scoring using
  synthetic artifact access plans, durable scheduler decision table, CLI
  decision inspection, deterministic scoring fixtures, and remote-node
  scheduler integration tests.
- Explicitly out of scope: real media execution, daemon scheduling loops,
  scheduling windows, dynamic throttles, production metrics endpoints, UI
  scheduler controls, real media transfer/object-store cost modeling, and
  policy-configurable scoring weights.
- Acceptance focus: scheduler choices are deterministic under fixtures,
  explainable to operators, and respect node/worker concurrency limits.
- ADR 0050 extension: root ownership is a hard eligibility predicate before
  scoring. Every byte-touching root for one operation must have the selected
  node as its logical owner.
- Verification expectations: scoring unit tests, concurrency integration
  tests, scheduler decision-log fixture tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 9 acceptance matrix tying each scoring
  factor to fixtures, logs, and scheduler behavior.

### Real Media CLI

#### Sprint 10: Real Ingest And FFprobe Worker

- Goal: introduce the first real media input path while preserving the
  provider boundary.
- Deliverables: explicit-path real scan command, hashing/location ingest,
  `ffprobe` worker, media snapshot persistence, file asset/version
  updates, and scan/report CLI JSON fixtures. Sprint 10 scan accepts a
  user-supplied file or directory path only; durable library roots and
  configured recurring library scans are a future task after explicit
  ingest is proven.
- Sprint 10 scan is explicit-path only: `voom scan --path <file-or-dir>`.
  Durable library roots, scheduled scans, watch loops, and policy-driven scan
  selection are deferred until after explicit ingest proves the identity and
  provider boundary. Media probing for this path is performed by the bundled
  out-of-process `builtin.ffprobe` worker. The delivered Sprint 10 path hashes
  local bytes in the control plane but does not invoke `ffprobe` in-process.
- ADR 0050 extension: #421 replaces that delivered scan boundary. The owner
  agent supervises distinct scan, hash, and probe capabilities, while the
  control plane receives only root-relative observations and bound evidence.
- Explicitly out of scope: staged artifact mutation, transcoding,
  remuxing, backup, daemon watching, durable library roots, configured
  recurring scans, and remote media transfer.
- Acceptance focus: CLI scan creates file assets, versions, locations,
  hashes, and media snapshots through an out-of-process provider.
- Verification expectations: ingest tests, `ffprobe` worker conformance
  tests, CLI golden-output tests, small fixture-media integration tests,
  documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 10 closeout matrix for scan, ingest,
  snapshot, and provider-boundary behavior.

#### Sprint 11: Staged Artifact Commit And Verification Worker

- Goal: make media mutations recoverable before adding mutation workers.
- Deliverables: staged artifact commit flow, verification worker,
  commit audit events, rollback/recovery tests, artifact verification
  report, and CLI inspection for staged/committed artifacts.
- Explicitly out of scope: transcode/remux workers, backup policy,
  daemon cleanup, and production rollback UX.
- Acceptance focus: generated artifacts are staged, verified, committed,
  audited, and recoverable on failure.
- Verification expectations: staged-commit tests, verification worker
  conformance tests, rollback/recovery tests, CLI golden-output tests,
  documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 11 acceptance matrix for artifact
  staging, verification, commit, audit, and recovery.

#### Sprint 12: FFmpeg Video Transcode V1

- Goal: run a policy-driven `transcode video to hevc` path through the
  durable media mutation flow.
- Deliverables: compiler/planner support for the V1 video-transcode
  operation, FFmpeg worker for H.265-in-MKV output, typed transcode
  request/result schema, progress mapping, staged artifact output,
  verification hook, staged commit integration, and CLI execution/report
  fixtures.
- Explicitly out of scope: audio transcode, codec ladders, named video
  profile settings beyond the default profile, MKVToolNix remux/track
  editing, backup, daemon scheduling, and UI media controls.
- Acceptance focus: a real policy plan containing `transcode video to
  hevc` executes through durable tickets, an out-of-process FFmpeg
  worker, staged artifact verification, and storage-owner commit.
- Verification expectations: policy/compiler tests, planner tests,
  worker conformance tests, transcode fixture-media integration tests,
  staged-commit integration tests, CLI golden-output tests,
  documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 12 closeout matrix for video transcode
  DSL, planning, execution, progress, verification, and commit behavior.

#### Sprint 13: Container Remux And Track Selection V1

- Goal: make container and basic track policy operations execute through
  real media workers.
- Deliverables: compiler/planner support for `container mkv`,
  `keep/remove audio|subtitle|attachment where ...`, `order tracks`,
  and `defaults audio|subtitle ...`; MKVToolNix worker; typed
  remux/track-edit schemas; progress mapping; staged artifact output;
  verification hook; staged commit integration; and CLI fixtures.
- Explicitly out of scope: audio transcoding, video encode profiles,
  backup, daemon scheduling, broad container editing beyond the V1 DSL,
  and UI media controls.
- Acceptance focus: policy-driven remux and track-selection plans run
  through the provider protocol and staged artifact commit flow.
- Verification expectations: grammar/diagnostic tests, planner tests,
  MKVToolNix worker conformance tests, remux/track fixture integration
  tests, staged-commit integration tests, CLI golden-output tests,
  documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 13 closeout matrix for container,
  track-selection, default-track, verification, and commit behavior.

#### Sprint 14: Audio Transcode And Extract V1

- Goal: make audio mutation policy operations executable before the
  real-media CLI milestone closes.
- Deliverables: compiler/planner support for `transcode audio to
  aac|opus where ...` and `extract audio where ...`; FFmpeg worker
  support for audio transcode/extract outputs; typed audio request/result
  schemas; language/channel preservation rules; staged artifact
  integration; verification; and CLI fixtures.
- Explicitly out of scope: multi-output sidecar bundle policy,
  speech-to-text transcription, backup, daemon scheduling, and UI media
  controls.
- Acceptance focus: policy-driven audio transcode and extract operations
  run through durable tickets, out-of-process workers, staged artifacts,
  verification, and storage-owner commit or bundle registration as
  appropriate for the operation.
- Verification expectations: grammar/diagnostic tests, planner tests,
  FFmpeg audio worker conformance tests, fixture-media integration tests,
  staged-artifact tests, CLI golden-output tests, documentation
  completeness scan, and `just ci`.
- Closeout documentation: Sprint 14 closeout matrix for audio
  transcode/extract policy, execution, artifact, and verification
  behavior.

#### Sprint 15: Video Profile Settings And Quality Profiles

- Goal: turn the default video transcode path into named, validated
  policy profiles suitable for real library use.
- Deliverables: durable video profile model, compiler references to
  named profiles, validation for encoder family, CRF, preset, tune,
  profile, level, pixel format, max width, max height, and copy versus
  transcode behavior; planner resource/quality estimates; CLI
  profile-inspection fixtures; and policy examples.
- Explicitly out of scope: daemon scheduling, UI profile editors,
  per-title automatic profile selection, hardware-specific tuning
  databases, and plugin-defined encode schemas.
- Acceptance focus: policies can reference named video profiles and the
  planner/worker path rejects unsupported or unsafe profile settings
  before execution.
- Verification expectations: profile repository tests, policy compiler
  tests, planner estimate tests, FFmpeg payload tests, CLI golden-output
  tests, documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 15 closeout matrix for named profiles,
  validation, planning, payload generation, and operator inspection.

#### Sprint 16: Real-Media Policy Workflow Completion

- Goal: make multi-phase real-media policy execution coherent from CLI
  scan through report.
- Deliverables: artifact chaining between real mutation phases,
  re-probing after mutation phases, bounded replanning at phase
  boundaries, compliance report updates from produced artifacts, durable
  workflow summaries for real-media plans, and full CLI
  scan/evaluate/plan/run/report fixtures.
- Explicitly out of scope: backup worker, sidecar ingest, daemon loops,
  Web UI, plugin SDK, and production packaging.
- Acceptance focus: a multi-phase policy combining video transcode,
  remux/track selection, audio mutation, verification, and commit can be
  executed and inspected through CLI JSON envelopes.
- Verification expectations: end-to-end workflow integration tests,
  artifact-chain tests, re-probe tests, bounded-replan tests, compliance
  report tests, CLI golden-output tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 16 real-media workflow closeout matrix
  tying policy phases to tickets, artifacts, snapshots, reports, and
  CLI outputs.

#### Sprint 17: Backup, Sidecar Ingest, And Real-Media CLI Closeout

- Goal: complete the real-media CLI milestone without introducing
  daemon or UI ownership.
- Deliverables: backup worker, sidecar asset ingest for generated and
  external V1 asset types, bundle/sidecar CLI views, backup report,
  library root and scan configuration CRUD, manual use-lease commands,
  policy/input-set/profile/scheduling-policy/safety-policy/external-system
  management commands required by the daemon, external-system health/read-only
  sync commands, issue action commands, sample real-media policies, full
  real-media workflow fixtures, and closeout
  documentation for the CLI milestone.
- Explicitly out of scope: filesystem watcher, background daemon loop,
  Web UI, plugin SDK, production packaging, and daemon-only configuration
  surfaces.
- Acceptance focus: CLI can scan, evaluate, plan, execute, inspect
  reports, show bundles/sidecars, preserve backups, manage daemon-consumed
  configuration, manage operator locks/issues, and preserve the out-of-process
  provider boundary for real media.
- Verification expectations: full CLI workflow integration tests,
  backup worker conformance tests, sidecar ingest tests, bundle CLI
  golden tests, daemon-readiness CLI golden tests, safety-policy fail-closed
  tests, sample-policy tests, documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 17 real-media CLI closeout matrix with an
  explicit daemon-readiness table mapping every Sprint 18-20 daemon input,
  policy, action, and recovery path to an existing CLI/API command and test.

### Daemon

#### Sprint 18: Watcher, Stability Rules, Scan Sessions, And Reconciliation

- Goal: turn one-shot scan behavior into continuous durable library
  observation.
- Deliverables: filesystem watcher, file stability/debounce rules, scan
  sessions, reconciliation for adds/modifications/removals/renames, and
  daemon status API for scan activity. The watcher reads only durable library
  roots and scan configuration created through the Sprint 17 CLI/API surface.
- ADR 0050 extraction: #419 delivers the manual durable scan-session and
  complete-traversal reconciliation substrate before the watcher. Sessions bind
  to root epochs and incarnation IDs; only successful complete traversal may
  infer absence. Watchers and debounce loops remain Sprint 18 work.
- Explicitly out of scope: background work scheduling, dynamic
  throttles, external sync loops, UI event streaming, and new configuration
  surfaces not already inspectable through CLI/API.
- Acceptance focus: library changes produce correct durable state after
  stability windows, and every watched root or scan rule is traceable to
  pre-existing durable configuration.
- Verification expectations: watcher fixture tests, reconciliation
  integration tests, daemon status tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 18 closeout matrix for watch,
  debounce, session, and reconciliation behavior.

#### Sprint 19: Background Scheduler Loop, Windows, And Throttles

- Goal: run queued work continuously under operator scheduling
  constraints.
- Deliverables: background scheduler loop, scheduling windows, dynamic
  throttles, lease-loop observability, daemon control/status surfaces,
  restart-safe loop state, and fail-closed enforcement of Sprint 17 scheduling
  and safety policy records.
- Explicitly out of scope: issue lifecycle loops, external sync loops,
  use lease cleanup loop, Web UI controls, production metrics, and any
  auto-execution mode not already allowed by durable CLI-configured safety
  policy.
- Acceptance focus: queued work runs continuously and windows/throttles
  affect leasing without changing policy results, while disallowed or
  insufficiently configured work becomes an inspectable blocked issue.
- Verification expectations: scheduler-loop integration tests, window
  and throttle tests, safety-policy blocking tests, restart tests,
  documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 19 closeout matrix for daemon
  scheduling, throttles, and restart-safe leasing.

#### Sprint 20: Daemon Recovery And Lifecycle Loops

- Goal: close the daemon MVP with recovery and lifecycle maintenance.
- Deliverables: issue lifecycle update loop, external-system health/sync
  loop, runtime use lease cleanup loop, stale recovery loop, restart
  recovery tests, and event streaming for API/UI clients.
- Explicitly out of scope: Web UI implementation, plugin SDK, approval
  gates, and production observability dashboards.
- Acceptance focus: the daemon recovers from restart, updates issues,
  cleans stale use leases, and runs external-system health/sync jobs.
- Verification expectations: lifecycle-loop integration tests, restart
  recovery tests, event-stream tests, documentation completeness scan, and
  `just ci`.
- Closeout documentation: Sprint 20 daemon MVP closeout matrix.

### Web UI

#### Sprint 21: Read-Only Operations Console

- Goal: make operational state visible without adding UI mutations.
- Deliverables: activity dashboard, queue/ticket views, job/lease views,
  worker/node health views, provider capability views, recent events,
  and API-backed loading/error states.
- Explicitly out of scope: UI actions, live streaming, library detail
  depth, policy reporting depth, and plugin management.
- Acceptance focus: operators can see what is running, waiting, failed,
  and why.
- Verification expectations: API route tests, UI component/route tests,
  accessibility smoke checks, documentation completeness scan, and
  `just ci`.
- Closeout documentation: Sprint 21 UI operations-console closeout
  matrix.

#### Sprint 22: Library And File Detail Views

- Goal: expose durable media identity and artifact history in the UI.
- Deliverables: library browser, file detail view, media snapshot view,
  file asset/version/location history, identity evidence timeline,
  media work/variant views, and bundle/sidecar view.
- Explicitly out of scope: UI mutation flows, live streaming, policy
  report dashboards, and plugin management.
- Acceptance focus: users can inspect a file asset's versions,
  locations, evidence, media work, variants, bundles, and sidecars.
- Verification expectations: API route tests, UI route/component tests,
  fixture data tests, documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 22 UI library/file closeout matrix.

#### Sprint 23: Policy And Reporting Views

- Goal: expose policy and operational reports without adding action
  workflows.
- Deliverables: compliance report view, issue board, quality score and
  retention views, external-system sync/path mapping views, active use
  lease indicators, and blocked-operation reports.
- Explicitly out of scope: UI actions, live event streaming, plugin
  management, and production analytics dashboards.
- Acceptance focus: users can inspect compliance, issues, quality,
  external sync, retention, use leases, and blocked operations.
- Verification expectations: API route tests, UI route/component tests,
  report fixture tests, documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 23 UI reporting closeout matrix.

#### Sprint 24: UI Actions And Live Event Streaming

- Goal: complete the Web UI MVP with actions and live updates.
- Deliverables: UI action flows backed by existing APIs, live event
  stream integration, action audit visibility, optimistic-state rollback
  behavior for failed actions, and end-to-end UI workflow tests.
- Explicitly out of scope: new backend workflow semantics, plugin
  marketplace UI, production packaging, and broad role-based access
  control.
- Acceptance focus: UI actions use the same API as CLI/daemon workflows
  and live state updates are delivered through the event stream.
- Verification expectations: API route tests, UI end-to-end tests,
  event-stream tests, failed-action tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 24 Web UI MVP closeout matrix.

### Plugin SDK

#### Sprint 25: Plugin Manifest, Layout, And Schema Registration

- Goal: define the minimum stable plugin package and schema model.
- Deliverables: plugin package layout, provider manifest, operation
  schema registration, result schema registration, compatibility fields,
  policy-compiler references to registered schemas, and schema fixture
  tests.
- Explicitly out of scope: SDK examples, distribution/marketplace,
  package signing, and UI plugin management.
- Acceptance focus: namespaced operation and result schemas can be
  registered, validated, and referenced by the policy compiler.
- Verification expectations: manifest parser tests, schema validation
  tests, policy-compiler integration tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 25 plugin schema closeout matrix.

#### Sprint 26: Provider SDK Examples And Conformance Runner

- Goal: make third-party provider development testable.
- Deliverables: SDK examples, identity provider example,
  external-system provider example, quality scorer example, conformance
  runner for plugin providers, and provider author quickstart.
- Explicitly out of scope: compatibility enforcement, marketplace
  distribution, package signing, and production install flows.
- Acceptance focus: example providers use the SDK and pass the public
  conformance suite.
- Verification expectations: SDK example tests, plugin conformance
  tests, documentation example checks, documentation completeness scan,
  and `just ci`.
- Closeout documentation: Sprint 26 provider SDK closeout matrix.

#### Sprint 27: Compatibility, Docs, And Sample Third-Party Provider

- Goal: close the plugin MVP with compatibility and installable example
  behavior.
- Deliverables: compatibility/version checks, sample third-party
  provider, provider-author documentation, install/validate workflow,
  compatibility error fixtures, and plugin upgrade notes.
- Explicitly out of scope: public marketplace, package signing policy,
  production sandboxing, and UI plugin management.
- Acceptance focus: version compatibility is enforced and a sample
  third-party provider can be installed, validated, and documented.
- Verification expectations: compatibility tests, sample provider
  integration tests, install/validate workflow tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 27 Plugin SDK MVP closeout matrix.

### Hardening And Release

#### Sprint 28: Safety Gates

- Goal: harden destructive and expensive operations beyond the
  pre-daemon safety baseline.
- Deliverables: richer approval workflows, rollback flows, backup-policy
  expansion, destructive-operation controls beyond add-only real-media
  commits, richer verification policies, safety audit events, and safety
  report fixtures.
- Explicitly out of scope: production packaging, broad observability
  dashboards, public security review, and marketplace trust metadata.
- Acceptance focus: common destructive operations can require approval
  and can be rolled back or explained from durable evidence without
  weakening the pre-daemon fail-closed safety policy.
- Verification expectations: approval-gate tests, rollback tests,
  backup-policy tests, safety report tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 28 safety closeout matrix.

#### Sprint 29: Observability

- Goal: make routing, failure, and lifecycle behavior inspectable.
- Deliverables: metrics endpoint, trace ID propagation across
  plan/ticket/worker/artifact/event records, scheduler decision logs,
  lifecycle report suite covering identity evidence, variant retention,
  issues, external sync, and use lease blocking, failure/routing
  explanation outputs, and observability fixture tests.
- Explicitly out of scope: release packaging, security review, plugin
  marketplace observability, and production SLO policy.
- Acceptance focus: operators can inspect why work was routed, paused,
  retried, blocked, failed, or cleaned up.
- Verification expectations: metrics tests, trace propagation tests,
  report fixture tests, scheduler decision-log tests, documentation completeness
  scan, and `just ci`.
- Closeout documentation: Sprint 29 observability closeout matrix.

#### Sprint 30: Production Readiness

- Goal: prepare VOOM for a production candidate release.
- Deliverables: installation packaging, upgrade and migration test
  suite, security review, sample policies, release documentation set
  covering user docs, provider-author docs, release process, and
  backup/restore, benchmark gates, and release-candidate checklist.
- Explicitly out of scope: new MVP feature areas, major schema
  redesigns, new worker classes, and new UI product surfaces.
- Acceptance focus: a fresh user can install, configure, scan, plan,
  execute, monitor, recover, and upgrade using released artifacts and
  documentation.
- Verification expectations: package/install tests, migration upgrade
  tests, benchmark gate runs, documentation checks, release-process dry
  run, documentation completeness scan, and `just ci`.
- Closeout documentation: Sprint 30 production readiness checklist and
  release-candidate acceptance matrix.

## Intermediate Milestones

- Foundation: Sprint 2 complete.
- Policy and planning MVP: Sprint 6 complete.
- Remote scheduling MVP: Sprint 9 complete.
- Real media CLI MVP: Sprint 17 complete.
- Daemon MVP: Sprint 20 complete.
- Web UI MVP: Sprint 24 complete.
- Plugin SDK MVP: Sprint 27 complete.
- Production candidate: Sprint 30 complete.

## Spec Review Notes

This spec intentionally keeps exact Rust crate names, DSL grammar details, API
schemas, and database column definitions for the implementation plan. The design
decisions fixed here are the architectural boundaries: durable jobs over
work-events, out-of-process workers, early remote nodes, artifact handles with
cost-aware placement, durable identity across work/variant/asset/version/location
layers, asset bundles as user-facing units, identity evidence as reportable
product data, external-system sync as durable state, issues with severity and
priority, named quality scoring profiles, runtime use leases, synthetic
providers as the first test spine, and separate media/scheduling/safety/node
policies.
