# Interrupted promotion recovery (#688)

## Problem

A completed byte publication followed by a failed address/placement transaction
cannot resume: source and target resolution reject the interrupted state before
recovery. The old low-level recovery also confuses source I/O failure with absence.

## Scope and authority

[#688 scope](https://github.com/randomparity/voom-v2/issues/688#issuecomment-7234791139)
freezes C1–C4 and the explicit historical hashing exception; ADR 0138 records the
choice. No node migration (#528), two-host acceptance (#425), retirement policy
(#678), commit-intent changes (#684), manifests, or migrations are included.
The existing transitional promotion owner stays in place; no caller moves owners.

## Design

Add a promotion-only canonicalization helper accepting an absent leaf or an
existing regular file while rejecting symlink components and preserving canonical
parent containment. Use it for promotion candidate resolution and original-source
layout resolution, including historical missing paths. Output target resolution
may accept an existing regular file. Resolve the configured output root before
creating directories; anchor configured-root aliases at that canonical root and
reject descendant symlinks and lexical escapes before creating parents. Reject
source and destination naming the same entry. Pre-promotion staging resolution remains
strictly new-leaf. Keep root availability, owner, library, and containment checks.

Reconstruct sidecar source layout from the earliest version's immutable commit
target path, validating its absolute normal-component shape as persisted data.
Compute common source/auxiliary directories from the full scoped tip set before
skipping already placed locations; a sibling's repoint cannot change retry layout.
These paths drive lexical layout only, never byte access. Scanned original-source
locations keep their existing rooted validation.

Low-level publication retains the source, including byte-equal existing-target
retries and copy fallback. It rejects missing sources and nonregular/symlink
sources or targets rather than inferring ownership. The orchestration layer alone
handles historical `NotFound`: load the location's file version and compare size
and hash through the existing regular-file observer before adopting the destination.
Verified historical adoption also reclaims the existing location-specific copy
temp under its existing lock before attempting the metadata transaction.
No other source inspection error enters recovery. Hashing is limited to this
historical branch and removed with #528, as explicitly authorized.

Address repoint and `placed` remain one caller-owned write-first transaction.
Only after its commit succeeds does best-effort source cleanup run. Keep existing
copy-temp locking and no-replace publication. Before truncating a recovered temp,
require its open handle to have a single hard link; refuse destructive restart on
platforms without the supported link-count proof. Concurrent stale attempts cannot
commit a repoint with an old epoch; their exact failure stage is unspecified. Cleanup failure
continues to warn and leaves an orphan rather than rolling back a committed address.

## Success

- C1: full terminal-promotion retry adopts matching historical destination bytes.
- C2: injected placement failure leaves source present and both durable facts unchanged;
  retry commits address/placement together and removes the retained source.
- C3: historical foreign bytes, symlinks, nonregular paths, containment escapes,
  same-entry cleanup, aliased copy temps, and non-NotFound source failures are refused without durable repoint.
- C4: existing scoped chain-tip, no-replace, copy-temp contention, and retained-result
  guards continue to hold in the local single-owner deployments below.

## Failure model

- Actors and deployments: local operators and concurrent resumes on a registered,
  available local storage-owner root; Linux and macOS CI.
- Invariants/assets: destination bytes are add-only; adoption requires identity proof;
  address and placement are atomic; no path traverses a descendant symlink.
- Accepted failure classes: post-commit crash or cleanup failure can leave an orphan
  source (existing bounded cleanup policy); hostile concurrent filesystem mutation
  after path validation remains the existing TOCTOU class, not a sandbox guarantee;
  interrupted metadata transactions remain errors until a retry is requested.
- Covered elsewhere: node-owned byte execution #528; two-host acceptance #425;
  retirement policy #678; commit-intent recovery #684. No automatic recovery of a
  lost destination or corrupt/mismatched durable identity is promised.

## Threat model

- Existing boundaries widened: output and candidate leaf resolution accepts an
  interrupted filesystem state. Local output files and persisted addresses are untrusted.
- Added boundary: historical destination identity must agree with a durable version;
  operator-approved observer reuse supplies bounded size/hash proof.
- Controls: existing root availability/owner/library checks, canonical parent and
  component symlink checks, regular-file validation, strict NotFound classification,
  byte comparison or durable hash proof, no-replace publication, epoch CAS, atomic DB update.
- Out of scope: a hostile actor concurrently replacing validated directories or file
  handles; broader node migration and network execution remain with #528/#425.

## Validation

Focused sibling tests exercise fault/retry through the real promotion entrypoint,
historical matching/mismatching targets, source I/O errors, and symlink/directory
refusal. Existing no-replace and temp-lock tests cover publication contention.
Run focused promotion/path tests, repository hooks, and `just ci`; require hosted CI.
