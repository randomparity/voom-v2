# ADR 0077: Owner-node scan execution

## Status

Accepted

## Context

Discovery, hashing, and probing still execute inside the control-plane process
(`crates/voom-control-plane/src/scan/{mod,discovery,hash}.rs`), and FFprobe receives a
control-plane-selected absolute path. The control plane therefore reads library bytes it may
not own, and the transitional local path is not race-free against concurrent ancestor
replacement (`docs/debt/0004`). ADR 0050 assigns byte ownership to storage-owner node agents;
ADR 0055 gave roots stable IDs, epochs, and provider-relative locators; issue #418/#419 built
the durable scan-session substrate (ADR 0067) whose routes accept ordered, idempotent,
completion-gated observation batches; issues #475–#478 built ticket-routed owner-local byte
work (ADRs 0069–0072): canonical artifact-access declarations, owner resolution gating before
scheduling, persisted owner evidence on every dispatch, and atomic guarded lease acquisition.
What is missing is any producer of that work: `scan_library` tickets have no production
producer, and the node agent has no scan-session code.

## Decision

Scan runs are ticket-routed onto the owner node and executed by three distinct out-of-process
workers supervised there.

**Request side.** `ControlPlane::request_scan_run(root_id)` replaces `scan_library_root`. It
fail-closes on root availability, requests one durable scan session (status `requested`, bound
to the root's owner node and current epoch), and creates one ready `scan_library` ticket whose
payload is a `WorkflowTicketPayload` carrying `scan_session_id` and `storage_root_id` in
`rendered_payload` plus the canonical read-only declaration on that root. The session ID rides
in scan work exactly as ADR 0067 requires; no pull queue is introduced.

**Execution side.** The node agent gains two new bundled worker binaries and reuses a third:

- `voom-scan-worker` implements `OperationKind::ScanLibrary`. It canonicalizes the root,
  walks it metadata-only, enforces root policies (leaf symlinks rejected, no escape from the
  canonical root, allowlist respected), classifies primaries and sidecars, and streams
  bounded candidate frames over progress messages, terminating with a traversal summary.
- `voom-hash-worker` implements `OperationKind::HashFile`. It opens the file by walking every
  path component beneath the canonical root without following symlinks, streams BLAKE3 over
  the bytes, stats before and after, hashes sidecars (SHA-256), and fails closed when facts
  changed mid-read.
- `voom-ffprobe-worker` continues to implement `OperationKind::ProbeFile`, now launched and
  supervised by the agent instead of the control plane. The path it receives is
  reconstructed by the agent as the canonical root joined with the validated relative
  locator — always absolute, therefore never option-like — but probing remains a pathname
  reopen: reference-passing through probing is #423's remaining work, so the probe leg does
  not yet bind an open object the way the scan and hash legs do.

Separate worker declarations yield separate capability grants (`can_execute`) derived at
activation (ADR 0057); scheduler eligibility (ADR 0072) is what prevents a scan worker from
acquiring hash work and vice versa.

The node agent owns a scan-session pump for `scan_library` leases: decode the payload, start
the session, dispatch enumeration to the scan worker, pipeline hash and probe dispatches per
candidate through its other children, assemble observations, submit ordered idempotent
batches, then complete or fail the session before settling the lease. Children never receive
control-plane credentials; only the agent holds the bearer token and incarnation fence.

Agreement is a pump-side predicate with an exact fact set: evidence attaches only when (a)
the hash worker's post-read stat equals its pre-read stat, and (b) the probe result's
`pre_probe` and `post_probe` facts each match the hash result's `size_bytes`, `content_hash`,
and `modified_at`. A mutation between hash read and probe read fails (b) and leaves the
observation evidence-less; nothing compares beyond this fact set anywhere else.

The predicate governs primary-file identity only. Sidecars are hashed on the node but never
probed — media metadata exists only for primaries — so a primary's sidecar digests ride
inside its evidence payload once the primary agrees, and no observation is ever emitted for
a sidecar alone.

**Evidence and publication.** Migration 0041 adds a nullable strict JSON `evidence` payload
to `scan_observations` (additive, ADR 0013 inventory registered). An observation carries
evidence if and only if current hash and probe results agree on stable facts; an
evidence-less observation records existence so a concurrently mutated file can never be
retired as absent, while publishing no identity. Each enumerated candidate gets exactly one
hash/probe attempt per session and is recorded immediately as evidence-less when that
attempt fails — the pump never re-dispatches a failed candidate, because the server-enforced
`(session_id, locator)` uniqueness would turn any later success into a duplicate-locator
conflict and an unbounded retry loop; a later scan session covers the file. Vanishing counts
differently from failing: a candidate that no longer exists when hash or probe reaches it
(ENOENT) yields no observation at all, because its absence is real and completion may retire
it; every other failed attempt (unreadable file, content drift, malformed media,
infrastructure error) yields an evidence-less observation that blocks false retirement.
Completion publishes policy-ready identity inside the completion transaction — same-address
replay, hardlink attach by inode facts, or fresh ingest with sidecar bundles — using the
DB-only relocation of today's persist logic, then retires unobserved pre-start locations
exactly as ADR 0067 specifies. The control plane never opens discovered bytes.

**Removal.** The control-plane-local scan pipeline is deleted: the discovery walk
(`scan/discovery.rs`), byte hashing (`scan/hash.rs`), candidate grouping and probe dispatch
with the direct-path entry points in `scan/mod.rs`, the filesystem checks of the old
`scan/library.rs`, and the direct-path CLI dispatch. Everything else that still serves
non-scan surfaces stays: `scan/worker.rs`'s bundled-ffprobe launcher and readiness helper,
and `scan/bootstrap.rs`'s built-in worker registration are consumed by audio/remux/transcode
commit probing and policy tool preflight today; #423/#424 own their later deletion or
relocation. `voom scan --root` requests the run, then polls session inspection until
terminal and prints the outcome envelope.

## Consequences

- A control plane host without access to library storage can now run complete scans; the
  owner node must be running its agent with all three workers declared.
- A mutated file degrades to an evidence-less observation instead of failing the session;
  content-level failures never publish stale identity, and infrastructure failures fail the
  session without partial reconciliation.
- Ticket failure or loss leaves the session `requested` until the inactivity deadline stales
  it; the session must then be re-requested by hand — ADR 0067 lets only the trusted local
  operator request sessions, so an unattended deployment stalls until a human re-requests
  the scan. Automating recovery is ADR 0067's decision to revisit, not this one's; scans are
  operator-initiated today, so no live path regresses.
- The workflow scanner-ticket result shape changes from per-file `{path, file_location_id}`
  rows to a run summary keyed by scan session; downstream consumption of scanner results must
  be reintroduced against published locations in a follow-up (#423-adjacent surface).
- Discovery and hash byte access binds to a component-wise, symlink-free descent from the
  canonical root — the race-free property debt 0004 demands for those legs. The probe leg
  still reopens a reconstructed absolute pathname until #423 lands reference-passing; the
  drift checks around each probe bound what that residual can publish, but they do not bind
  an open object.
- Observation rows now carry up to one strict evidence payload each. Batches are bounded by
  both the 1000-observation route limit and an estimated serialized-batch byte budget under
  the API's request-body cap (~1 MiB), counting locators, identity strings, timestamps, and
  evidence alike: the pump flushes whichever bound binds first, so dense or deep-path roots
  produce more, smaller batches instead of a deterministically rejected submission. A single observation is bounded too: a primary contributes at most 64 sidecar
  digest entries to its evidence payload, and a primary beyond that — or whose evidence
  alone would exceed 64 KiB — degrades to an evidence-less observation with the overflow
  counted, so no single file can make its batch permanently unsubmittable.
- ADR 0067's 100,000 cumulative-observation session ceiling is inherited unchanged: a root
  enumerating more than that fails batch acceptance deterministically and re-requests
  reproduce the failure, where the transitional local scanner had no ceiling. Raising or
  chunking the cap is ADR 0067's decision to revisit, not this one's.
- The scan path stops consuming `local_node_id`; the field itself keeps its
  transform/commit consumers (artifact stage and commit preparation, policy verification,
  audio/remux/transcode source selection, workflow promotion) owned by #423 and successors
  and is not removed by this change.

## Later decision (2026-12-26, #1325)

The rule above, that a file which was not read does not count as gone, held only for single files
that the walk had found. A folder that the walk could not read was counted as skipped, and all known
files in it were retired.

- The scan worker's result names the files and folders that are there but could not be read, relative
  to the root. The completion request passes them on, and completion does not retire a location at or
  below one of them. What does not exist any more is not named.
- A folder that could be read only in part is named as a whole, and so is one below the root of
  which more than 16 entries could not be read. The files that were found in it are recorded as
  usual. Files that are deleted below a named folder stay known until a scan can read it.
- Files on storage that went away look the same as deleted files. The scan therefore also fails if
  its root cannot be read at the end, or is then on another device than at the start. Inode numbers
  are not compared, because network file systems can give the same folder a new one. This does not
  notice storage that goes away and is back before the end, or another file system that is mounted
  below the root and goes away.
- The agent's log also names each file that was found but gave no usable facts.
- The scan succeeds and the agent's log names the paths. It fails, and retires nothing, if the root
  itself cannot be read, or if the names take more than 32 KiB.
- The field is left out when it is empty. An older control plane refuses a completion that has it, so
  that scan fails and retires nothing. An older agent refuses a worker's result that has it, with the
  same effect. With an older worker, unread folders are handled as before.
- An empty folder where storage should be mounted can be read, so the files in it still count as gone.

## Later decision: sidecars count as seen (2026-12-27, #1342)

Only main files have observations; their sidecars are listed in the evidence. Completion looked for
observations only, so every second scan retired all sidecars and the next one added them as new
files.

- Completion does not retire a location that the evidence of this session lists as a sidecar.
- A main file that was seen without evidence, or that could not be read, says nothing about its
  sidecars. The known ones in its bundle stay until a scan gets evidence for the main file again.
- This needs the main file that the sidecar is recorded with. If another main file without evidence
  took its place or appeared beside it, the sidecar is still retired, and the next scan with evidence
  adds it as a new file.
- The same happens to a sidecar outside a folder that could not be read, if its main file is inside.
- Files that earlier scans recorded twice are not merged.

## Later decision: extracted audio is a sidecar (2026-12-27, #1359)

`extract audio` delivers `.ogg` files, which scans did not know. So a scan with evidence for the film
retired the audio file beside it.

- A scan lists an `.ogg` file whose name extends the name of a main file, with the role
  `external_audio`. In a library root that allows `ogg` for main files it stays a main file.
- The extraction has recorded the file, its role and its film. A scan keeps this record as it is, even
  if another film is beside the file now, and retires it only if the file is gone or has other content.
- A scan does not record `.ogg` files that VOOM did not make.
- Extracted audio without a main file of that name in the library root is still retired by a full scan.
  This happens in a root for output that has only the extracted audio.
- When films in several folders have the same name, the audio can be listed with one that has no
  evidence. Then a full scan still retires it.
- An older node agent or control plane refuses the new role, so the scan fails and retires nothing.

## Considered & rejected

- **Execute scan/hash inside the node-agent process.** judgment: simplest wiring, but it
  collapses the distinct scan/hash worker boundary the issue requires, forfeits the crash
  isolation and restart budget of `ChildSupervisor`, and contradicts the out-of-process
  pattern every other byte-touching executor follows (ADR 0002).
- **A dedicated evidence submission route beside batches.** judgment: a second mutable path
  into session state would need its own ordering, idempotency, and capacity rules that the
  batch ledger already provides; evidence rides the observation it belongs to.
- **Publish identity during batch acceptance.** verified: ADR 0067 §Consequences states batch
  acceptance is provisional catalog evidence and completion is the only absence
  linearization point; publishing earlier would make a failed session leave partial catalog
  mutations that cleanup must undo.
- **Keep the built-in ffprobe launcher and let the CP hand paths to it remotely.**
  verified: debt 0004 records that pathname reopen cannot bind a dispatched request to the
  validated object; moving supervision to the owner node is #421's stated expected behavior,
  and full reference-passing stays with #423.
- **Fail the whole session when any file mutates mid-hash.** judgment: one unstable file
  would veto an otherwise complete traversal; recording existence without evidence preserves
  the no-stale-facts guarantee at strictly lower cost.
- **Keep the transitional control-plane-local scan path until #423's reference-passing
  design lands.** judgment: it avoids new worker surface today, but ADR 0050 already
  commits byte ownership to the owner node, debt 0004 records the current path as not
  race-free, and the durable session substrate this builds on is otherwise unused — waiting
  keeps a known defect alive for no simplification that survives #423.
- **Harden the probe leg now with a root+locator payload and worker-side component-wise
  descent.** judgment: it would narrow the ancestor-replacement residual before #423, but it
  adds a second addressing mode to the shared `ProbeFileRequest` contract that #423 replaces
  one issue later, and debt 0004 explicitly warns against duplicating or preempting the
  dispatch-reference contract; the pre/post drift checks bound what the pathname reopen can
  publish in the interim.
- **Keep session orchestration in the control plane while owner-node workers do the byte
  work.** verified: it is structurally simpler, but ADR 0067 gates every start/batch/success/
  failure route on the remote-node bearer token plus the current-incarnation fence, so only
  the agent can drive a session — a control-plane pump has no authorized caller.
