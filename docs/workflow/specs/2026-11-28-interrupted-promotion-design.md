# Interrupted promotion recovery (#688)

## Problem

A completed byte publication followed by a failed address/placement transaction
cannot resume: source and target resolution reject the interrupted state before
recovery. The old low-level recovery also confuses source I/O failure with absence.

## Scope and authority

[#688 scope](https://github.com/randomparity/voom-v2/issues/688#issuecomment-7256140337)
freezes C1–C4 and the explicit historical hashing exception; ADR 0143 records the
choice. No node migration (#528), two-host acceptance (#425), retirement policy
(#678), commit-intent changes (#684), manifests, or migrations are included.
The existing transitional promotion owner stays in place; no caller moves owners.

## Design

Add promotion-only canonicalization accepting absent leaves and ancestors or an
existing regular file, rejecting byte-path symlinks and preserving canonical
containment through the nearest existing ancestor without creating paths. Use it for promotion candidate resolution and original-source
layout resolution, including historical missing paths. Output target resolution
may accept an existing regular file. Resolve the configured output root before
creating directories; anchor configured-root aliases at that canonical root and
reject descendant symlinks and lexical escapes before creating parents. Reject
source and destination naming the same entry by parent filesystem identity as well
as path equality; canonical spelling alone does not remove bind-mount aliases. Pre-promotion staging resolution remains
strictly new-leaf. Keep root availability, owner, library, and containment checks.

Reconstruct sidecar source layout from the earliest version's immutable commit
evidence. Validate its rooted target and display-path consistency, then anchor
its relative suffix at the canonical registered root; configured aliases and `..`
spellings must not change layout. Do not inspect the vacated leaf: it may now name
an unrelated directory. Actual source and destination byte paths retain their guards. Compute common source/auxiliary directories from the full scoped tip set before
skipping already placed locations; a sibling's repoint cannot change retry layout.
An auxiliary source contributes only when it belongs to that artifact's own
working directory. For an already-placed tip, reconstruct its working-directory
association from its own immutable terminal commit target. A primary original
under a different operation cannot change first-pass sidecar destinations.
Immutable reconstruction belongs only to first-version locations produced by the
current scoped promotion batch; an input sidecar born in an earlier workflow
keeps its current location even while promoting a later derived result. Ordinary
workflow admission and source-root calculation keep the first version’s current
rooted location and strict existing-file checks; they do not consult its former
staging root. Within the batch, scanned originals retain strict validation too.
Only a recordless original that is itself the matched promotion candidate may
reuse its already validated optional source path before destination identity proof.
When no scoped tip still matches a working directory, validate the current placed
files and retain skip diagnostics, then return without reconstructing historical
layout. Such a completed batch does not depend on its former staging root.
The reconstructed paths drive lexical layout only, never byte access. A pre-upgrade retry could already
have published under its reduced remaining-tip layout. Historical recovery checks
exactly two derived candidates: the stable full-scope layout and the legacy
remaining-scope layout. Deduplicate identical paths and require exactly one durable
size/hash match; zero or multiple matches fail closed without repointing. No
filesystem search is introduced. Historical probes do not create missing candidate
parents. Source-present publications use the stable layout.

Low-level publication copies into an independent inode and retains the source.
Retry accepts an existing byte-equal regular output only when its inode is distinct
from the source. A shared inode from an earlier publisher requires manual
reconciliation before retry. It rejects missing sources and nonregular/symlink
sources or targets rather than inferring ownership. The orchestration layer alone
handles historical `NotFound`: load the location's file version and compare size
and hash through the existing regular-file observer before adopting the destination.
Verified historical adoption reclaims a location-specific partial only when its
locked open handle is the same inode as the verified destination; otherwise leave
it intact. Inspect a potential association read-only without creating or locking an
unrelated partial. Cleanup failure leaves an associated partial with a warning.
This happens before the metadata transaction. Source-present copies
reclaim a stale reserved name by locking and unlinking its single-link partial
before allocating a fresh private file. Existing descriptors keep referring to
the old partial. After copying, the publisher applies the source’s ordinary Unix
mode bits, capping owner or group grants at the source’s other permissions where
the respective identity differs. Special permission bits are excluded.
Uninspectable optional historical partials are preserved with a warning throughout
identity inspection, locking and cleanup. Historical cleanup uses a nonblocking
lock; busy associated partials remain intact. Unix parent identity uses metadata
so a search-only directory does not require a read-open. A derived
legacy temp name that exceeds the filesystem’s name limit selects the shorter
reserved sibling `.voom-promote.location-<id>.partial` for source-present work.
Other creation failures propagate.
No other source inspection error enters recovery. Working-directory discovery
propagates non-NotFound errors before candidate selection; unused absent operation
directories remain layout placeholders and do not cause filesystem writes. A
scoped staged tip under a removed working directory still reaches identity proof.
Unmatched scoped tips retain the existing-file check before the skip policy, so
a missing already-placed output cannot silently terminalize successfully. Hashing is limited to this
historical branch and removed with #528, as explicitly authorized.

Address repoint and `placed` remain one caller-owned write-first transaction for
results with commit records; recordless results retain address-only updates.
Only after its commit succeeds does best-effort source cleanup run, and only for
source-present publication; historical adoption retained no source to remove. Keep existing
copy-temp locking and no-replace publication. Reclaim a recovered temp only after
proving single-link ownership. Platforms without that proof fail closed. Concurrent stale attempts cannot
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

After anchoring a trusted root prefix, refuse parent traversal through an
unresolved descendant before normalization. Ordinary missing suffixes remain
valid for creation and historical probing; existing-parent traversal keeps its
prior behavior. Discovery skips a genuine unresolved `NotFound` directory spelling,
propagates inspection errors and preserves current-tip checks when configured
pairs are skipped. An explicitly empty promotion plan remains a no-op.

Configured output-root spellings retain their literal trusted prefix. A normalized
alternate prefix is accepted only after resolving to the same canonical registered
root; both creation modes keep descendant-symlink and containment checks.

Placement eligibility and durable locator syntax are checked before output-parent
creation. Source-present reserved-partial acquisition uses no-follow, nonblocking
opens, and its cleanup opens existing files only. Unsupported no-follow platforms fail closed
for that opener. Historical cleanup instead uses metadata type checks, read-only
inspection, a nonblocking lock and inode revalidation.
Historical verification rejects a metadata-size mismatch before hashing, retaining
regular-file validation and the observed size/hash comparison for compatible files.

## Failure model

- Actors and deployments: local operators and concurrent resumes on a registered,
  available local storage-owner root; Linux and macOS CI.
- Invariants/assets: destination bytes are add-only; adoption requires identity proof;
  address and placement are atomic; no byte path traverses a descendant symlink.
  Historical authority is exactly the two approved derived paths. For sidecars
  under `work/first`, `work/sub/second`, `work/sub/deep/third`, two old partial
  passes can publish the last result under `deep/third`, outside both the stable
  `sub/deep/third` and remaining-tip flat layouts. This existing authority bound
  implies a fail-closed no-match, with checked paths and IDs for manual reconciliation;
  the coordinator performs no additional reads or search.
- Accepted failure classes: post-commit crash or cleanup failure can leave an orphan
  source (existing bounded cleanup policy); hostile concurrent filesystem mutation
  after path validation remains the existing TOCTOU class, not a sandbox guarantee;
  interrupted metadata transactions remain errors until a retry is requested.
  Source-present copy temps retain the promoter-owned reserved namespace from
  spec `promotion-cross-fs-resume-recovery-257`, D1; planting an unrelated single-link
  file inside that reserved namespace is outside this retained contract, as approved
  in the scope continuation. Ordinary multiply linked aliases still fail closed.
  Historical recovery leaves unassociated partials intact rather than claiming ownership;
  failed cleanup of a proven associated partial can leave its hard link with a warning.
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
historical matching/mismatching and ambiguous stable/legacy targets, source and
working-directory I/O errors, symlink/directory refusal, and associated versus
unassociated historical partials. Existing no-replace and temp-lock tests cover publication contention.
Run focused promotion/path tests, repository hooks, and `just ci`; require hosted CI.
