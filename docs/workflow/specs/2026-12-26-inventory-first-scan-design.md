# Inventory first for large media libraries

Proposal for review, 2026-12-26. The commands, schema and performance targets below are proposed.
The existing full scan remains the compatibility contract.

[ADR 0187](../../adr/0187-inventory-first-scans.md) describes the implemented subset.
The initial implementation stores sightings in scoped sessions, resolves sidecars on
verification and admits one request per idle root. The runbook covers the
[available commands](../../runbooks/operator-real-media-execution.md).
Bulk scheduling, filtering and background budgets remain proposals. The SMB scale results
below cover the implemented inventory command.

## What should be fast

An operator should be able to find a movie by path, see its size and modification time, and
choose it for verification while thousands of other movies are still being discovered. This
requires directory entries and file metadata. It requires **zero media or sidecar payload bytes**.
Codec, duration, tracks, content equality and policy eligibility can wait. A user who only
browses a library should be able to leave the other movies unverified indefinitely.

### Evidence from one SMB library

Release builds at `508351441b` and with the local read/hash overlap change, baseline first.
Times are seconds. The first row measures the scan worker through its terminal result.
The second measures the waited CLI through publication into separate empty local databases.

| Work | Baseline | Overlapped reads |
|---|---:|---:|
| Discover 5,463 videos, 12.90 TB, zero skips | 91.09 | 91.04 |
| Full scan of one 3.46 GB movie folder | 148.35 | 146.87 |
| Owner hash window within that scan | 55.75 | 54.99 |
| End of owner hash to start of ffprobe | 47.37 | 48.28 |
| ffprobe tool time | 0.098 | 0.086 |
| Other session time, including post-check and publication | 44.77 | 43.38 |

The two walks agreed on ordered paths, lengths and modification times. Both scans matched
the independent pre-scan digest and produced the same three-stream snapshot after excluding
the probe timestamp. The run stopped after one pair, before the independent final checksum.
These observations locate costs. They establish neither a repeatable speedup nor a measured
time for a durable inventory. The session components exclude CLI overhead.

The [owner pipeline](../../../crates/voom-node-agent/src/scan_session.rs) waits for enumeration,
hashes the primary for identity, hashes associated sidecars and requests a probe. The
[probe worker](../../../crates/voom-ffprobe-worker/src/handler.rs) checks the primary against
that identity before and after ffprobe. The first check can reject a replacement since hashing.
The second can catch a change that persists across probing. Agreement at those boundaries
cannot prove that the pathname never changed between them. The tool can also
[scan packets](../../../crates/voom-ffprobe-worker/src/video_facts.rs) for an unstated bitrate.
The short tool time here is specific to this file.

Under [ADR 0120](../../adr/0120-phase-specific-media-evidence.md) and
[ADR 0145](../../adr/0145-ext4-xfs-probe-hash-reuse.md), SMB gets both full rechecks even with
guarded reuse enabled. On a tested network mount the change time followed restored mtime.
The [lazy hashing experiment](../../media-evidence-baseline/lazy/README.md) missed same-size
interior edits outside its first and last 64 KiB samples. Verifying the later bytes could release
a plan computed from earlier facts. No sampled hash or matching stat may grant that authority.

Three logical hash passes over this library mean 38.71 TB before tool and sidecar reads.
At the observed approximate 62 MB/s, one pass supplied entirely by the share would take
about 58 hours, three about 173 hours. Caches change network traffic. In the movie pair the
hash and probe workers together read about 10.39 GB per run and host-wide CIFS counters
rose about 9.0 GB per run. The counters include unrelated activity. The strongest lever is
how many bytes a user asks to verify.

### SMB inventory acceptance

Three release pairs on the same unchanged share, with no explicit cache flush or warm-up.
Walk measured dispatch through the terminal scan-worker result on `508351441b`.
Inventory measured `voom scan --inventory-only` from CLI launch through successful exit,
including durable publication to a fresh local database each time. Setup was untimed.
Only the scan worker was registered on the owner. A second process polled SQLite at
roughly 15 ms intervals. First visibility is measured from CLI launch, so it includes
time before discovery. All three first rows were visible while the session was running.

| Pair | Walk (s) | Inventory (s) | Inventory minus walk (s) | First row (s) |
|---|---:|---:|---:|---:|
| 1 | 96.674 | 93.749 | -2.925 | 0.381 |
| 2 | 93.033 | 92.268 | -0.765 | 0.349 |
| 3 | 100.107 | 98.800 | -1.308 | 0.367 |
| Median | 96.674 | 93.749 | -1.308 | 0.367 |

Pairs 1 and 3 ran the walk first. Pair 2 ran inventory first. Compute the median
of the three paired differences directly. Both scale limits passed (120 s total and 30 s overhead).
Small differences include timing variation. Neither arm performed full verification.

All six runs matched an independent listing of 5,463 distinct primary paths,
12,902,460,576,355 bytes and nanosecond modification times with zero skips. Each
inventory matched through both the database and six CLI pages. SQLite integrity and
foreign keys checked cleanly. Each database had one successful scan ticket, no tool
runs, no verification evidence, no published media versions or snapshots and no
advance of the full-scan pointer. This tree had no associated sidecars.

| Process | Median logical bytes read | Maximum peak RSS (KiB) |
|---|---:|---:|
| Baseline walk worker | 1 | 18,980 |
| `voom-scan-worker` | 0 | 11,192 |
| `voom-node-agent` | 0 | 13,844 |
| `voom-api` | 173,289,516 | 27,032 |

Logical reads are Linux `/proc` `rchar` deltas including local I/O. Peak RSS is the
process high-water mark including startup. Host-wide CIFS read operations and bytes
read both increased by zero in every run. Directory and metadata traffic still crossed
the network. Host counters do not isolate this share.

## Operator contract

| Proposed or existing operation | What completion means |
|---|---|
| `voom scan --root <id> --inventory-only` | Recommended first import. Wait for the metadata walk and durable inventory batches. Return inventory run ID, coverage, primary and sidecar counts, exclusions and errors. No automatic full reads. |
| `voom inventory list --root <id>` | Page by stable inventory ID with `--after-id`. Filter by path or verification state. Report last seen, verification time, pending work and failures separately. |
| `voom inventory verify --id <id>` | Prioritize one primary and its associated sidecars. Return the durable request ID. If grouping is incomplete, show that it is waiting for the walk. |
| `voom inventory verify --root <id>` | Explicitly queue outstanding work for the latest complete inventory. Expose counts and bytes remaining, paused, blocked and failed. |
| `voom scan --root <id>` | Preserve today's full scan, snapshot refresh, completion and retirement semantics. `--no-wait` still acknowledges a request. Existing automation gets no earlier success. |

Use the existing single JSON envelope. A partial walk returns a runtime error with its run ID,
counts and diagnostic details. Keep its accepted rows visible. A successful inventory says
nothing about verification coverage. Display both counts even when the first is 100%.
Root verification drains outstanding work once. A new explicit full scan still refreshes
unchanged files under [ADR 0131](../../adr/0131-explicit-media-snapshot-refresh.md).

## Durable inventory and coverage

Store accepted run membership and observed revisions separately from the current entry
per `(StorageRootId, ProviderRelativeLocator)`.
Give the entry its own typed ID and monotonic revision. Persist role, observed size, mtime,
provider object identity when available, last-seen run and time, and any associated primary.
Keep the latest successful verification reference and timestamp distinct from the observed
fields. Never synthesize a `FileVersionId`, content hash, stability interval or media snapshot.
The existing [publication path](../../../crates/voom-control-plane/src/scan/publish.rs) skips
evidence-less observations. Posting one now and a second observation later would also violate
the per-session locator constraint in [the schema](../../../migrations/0001_schema.sql).

1. Admit one traversal at a time per root using existing root, configuration and owner checks.
   A durable ticket leases the walk to the storage owner. The control plane handles records
   only, as required by [ADR 0050](../../adr/0050-node-owned-storage-and-byte-blind-control-plane.md).
2. Stream metadata from the out-of-process scan worker during traversal. Both the
   [walker](../../../crates/voom-scan-worker/src/walk.rs) and the owner currently accumulate
   results. Change both boundaries for inventory. Send the first primary immediately, then
   flush at 256 entries, 512 KiB or 500 ms, whichever comes first. Bound unacknowledged
   batches and apply backpressure. Preserve confinement, symlink and `.voom-held` exclusions.
3. Commit ordered batches with their replay outcome and progress in one transaction. Bind
   sequence and payload to the run. Exact replay returns the stored outcome. Reject gaps,
   changed replays and duplicate locators. A second database reader can list committed rows.
4. Record sidecars individually. The [matcher](../../../crates/voom-scan-worker/src/discover.rs)
   considers stems across the root, with longest-match and lexical tie breaks. Finalize
   associations against the complete set using those rules at the owner. Keep the inventory readable
   during grouping. Hold verification for this run until grouping succeeds. A match here
   confers no bundle membership.
5. Distinguish deliberate exclusions from lost coverage, including failed directory reads,
   depth limits and stat errors. Only a successful walk with every batch and association
   acknowledged may mark unseen pre-start inventory entries missing. Check the starting
   high-water mark and exclude newer observations. Partial, expired and cancelled runs
   retain positive sightings and make no negative claims. Restart with a fresh walk.
   Inventory and targeted verification never retire unseen file locations or advance
   `last_scan_session_id`. Only a successful full traversal may reconcile verified absences
   under [ADR 0144](../../adr/0144-batch-time-scan-publication.md).

## Verification and authority

Separate presence, verification history and work state. A row can be present, last verified
yesterday and waiting for a refresh. Report the age of those facts.

| Evidence available | Allowed use |
|---|---|
| Seen only, waiting, failed or changed | Browse observed fields, request verification, inspect the error. No inferred duplicates, rename, policy input, plan, transform or commit from this observation. |
| Agreed evidence published for this revision | Show probe facts as of verification. Allow normal selectors to use the published version and snapshot. Plans pin both. |
| Missing or superseded | Show history. Exclude this address from new selection. Preserve unrelated live aliases and historical pins. |
| Pinned work about to execute | Require existing lease, owner, source revalidation and commit checks. A stale input must fail. No inventory state can bypass a check. |

A changed stat, object identity, disappearance, reappearance or changed sidecar set or member
advances the affected primary revision. Invalidate its current verification link in the same
transaction. Until grouping settles, expose the pending association state. A matching walk
updates last seen without resetting queue age or claiming fresh verification. An invisible
same-size edit can leave an old verification on display with its original time. A requested
refresh always reads the bytes. Never create a provisional executable plan or promote one
by attaching a later digest. Build a new plan from the published evidence.

For existing catalogs, keep verified locations usable before their first inventory unless
a conflicting observation is known. An initial inventory has no verified link, even
when a prior version exists at the path. Compare it with the existing scan facts to
flag known changes. Never link a new sighting to old evidence by path alone.
When an address is known stale, apply the exclusion to new policy input selection, including
`--root` and `--all`, even if its old location has yet to be retired. Count excluded entries
in selection diagnostics. Retain pinned input sets and their existing failure behavior.
This selection change needs an explicit amendment to ADR 0144.

### Work admission and publication

- Default to on-demand verification. An operator may enable a per-root schedule with a byte
  budget per window. Preserve the unique active scan session per root. Admit against
  estimated logical reads including rechecks, report actual traffic separately, and surface
  items larger than the budget. A pause stops new dispatch. Make no hard network rate claim.
- Persist requests and their selection boundary. For a root request, page over the captured
  run. Persist each page of pending requests and the cursor atomically. Skip superseded
  revisions with a count. Coalesce requests per root, primary and revision, including an
  on-demand priority upgrade. When the root is free, atomically admit one request with
  its session and ticket. Use tickets and leases for execution. Events only record facts.
  Give the oldest background item every fourth admission under sustained foreground demand.
  Recover leases on restart, bound retries and preserve the last error.
  Cancellation cannot publish a partial digest.
- Represent targeted verification with an explicit file-scoped scan session so batches,
  tool provenance and evidence keep their real session IDs. Scope is durable, defaults to
  root for existing rows, and is checked at admission, lease recovery and completion.
  File scope can publish one selected primary and its sidecars. It cannot enter root
  reconciliation, even after retry or replay. At each admission boundary give a waiting
  traversal precedence over the next file. Never hold the root for an entire backlog.
- Capture root epoch, owner, incarnation, lease, locator, revision and finalized
  sidecar membership. Recheck access and metadata at the owner. Run the existing
  hash, sidecar and probe pipeline. Reject changed observations and invalidate outstanding
  work when its root binding changes. If the walk fails, mark requests waiting on it blocked.
  Recheck all fences in the publication transaction,
  including conflicts with newer verified writes. A stale result cannot replace newer facts.
- Commit accepted evidence, publication mark, events, tool bindings, replay outcome and
  inventory reference together. Use the same identity resolution for full and targeted
  publication, including hardlinks, swaps, changed files in use and held originals. Update
  inventory on a full scan too. Only actual publication marks the revision verified.
  Disagreement, oversized evidence, missing sidecars and protected replacements leave
  visible reasons and no new eligible identity. A later retry starts from current evidence.

## Can verification itself use fewer reads?

One complete read establishes a new BLAKE3 identity when there is no trusted content version.
The two additional reads bind a separate worker's probe to that identity on a mutable source.
Retain them for ordinary SMB verification initially. Moving all three to an unbounded
background queue would still consume the same library bandwidth.

For mutable SMB the first candidate to evaluate is **two passes**. Have the owner supervise
one out-of-process operation that computes the authoritative hash with the existing stability
checks immediately before probing, then independently hashes again afterwards. This would
remove the interval occupied by a separate owner pass and preserve two boundary digests.
It would also remove an independent observation. A writer could alter bytes during the first
pass, or substitute and restore a file across a path reopen. Require a separate evidence
decision and the fault tests below before accepting that difference. Two passes still cost
about 116 hours at the illustrative rate, so this cannot solve initial import on its own.

For **one source pass**, hash while capturing an immutable source version at the storage
owner, then probe that same version from a private local copy.
Require a storage guarantee that pins the source throughout capture and a way to check
whether the live locator still denotes that version before publication. Keep any repeat
reads local. Reserve bounded scratch space first, isolate it from scans, and clean up after
failure, cancellation or restart. A local copy alone cannot rule out a torn read of a mutable
SMB file. The measured share has no demonstrated version guarantee. Leave the existing
fallback in force there. Running the owner directly on the storage host can also avoid
client SMB traffic where deployment permits it.

## Acceptance gates

The SMB results above cover the scale gate. The remaining criteria describe the broader
redesign, including work beyond the current implementation.

1. **Visibility and I/O.** With hash and probe workers unavailable, import into a fresh
   database and query it from a second process before the walker finishes. Require the
   first committed primary within two seconds of its discovery. Trace owner and worker
   reads and assert zero primary and sidecar payload reads, zero probe launches and zero
   verification tickets without an explicit request or schedule. Repeat on an unchanged
   root and after changing one movie. Verify only that movie and its associated sidecars.
2. **Scale.** Pair the current walk with inventory on the same unchanged SMB tree for
   three fresh databases, alternating order. Match all 5,463 primary paths, sizes and
   mtimes on the reference corpus. Compare sidecar grouping separately. Target a median
   of at most 120 seconds from request through durable inventory and no more than 30 seconds
   median overhead over the paired walk. Report time to first row, total time, peak memory,
   logical reads and host CIFS deltas separately. A worker-only walk cannot pass this gate.
3. **Identity.** Compare targeted and full verification in separate databases on the same
   fixtures. Require matching full hashes, normalized probe facts, bundle membership,
   hardlink and rename outcomes, tool provenance and snapshot refresh behavior. Check
   unchanged history and correct handling of protected replacements. Assert no false
   retirement of siblings, including sidecars, on targeted success.
4. **Adversarial changes.** Exercise restored-mtime interior edits before verification,
   during hashing, after earlier verification and between planning and use (O1, O10,
   O13 and O15). A matching listing must never refresh the old proof. Recompute facts
   from the observed bytes or fail closed on disagreement. No stale plan may gain authority
   from a later hash. Test owner replacement, sidecar reassignment and late lease results.
5. **Recovery.** Inject a lost acknowledgement, different replay, crash between pages,
   inaccessible subtree, cancellation, full database and expired lease. Assert exact replay,
   no orphan or duplicate work, bounded retry, no absence on incomplete coverage and
   no root pointer movement from file scope. Exercise pause, budget exhaustion and fairness.
6. **Contract changes.** Before rollout, record the scope and selection decisions in an ADR.
   Exercise migration through `voom init`, read-only open without migration, existing-root
   upgrade, coordinated worker and node protocol version checks, durable payload validation
   and CLI envelopes. Verify rollback with compatible readers or restore a pre-upgrade backup.
7. **Fewer verification reads.** Require a separate evidence decision before changing the
   SMB fallback. Account for logical hash reads separately from tool reads and network
   traffic. Require two hash passes for the combined operation or at most one source pass
   per immutable capture. Compare with the current three-pass path under controlled caching.
   Inject a write during each read, replacement followed by restoration, scratch exhaustion
   and a crash. Require matching reference hashes and probe facts on clean inputs, rejection
   of stale bindings and fallback on unsupported storage. Reject any candidate that publishes
   mixed evidence, misses a change the baseline detects or loses source revalidation.
