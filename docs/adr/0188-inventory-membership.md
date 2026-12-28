# 0188 — Save membership after a complete inventory

## Status

Proposed. Extends [ADR 0187](0187-inventory-first-scans.md).

The following rollout supersedes the order in Consequences. #1366
stages pages of nonempty groups in the caller’s transaction. A rejected
page leaves no partial writes. #1376 checks latest inventory sources
before completion. Batch acceptance checks only incoming paths, while
completion may run later and also changes omitted entries.

The highest live location ID at scan start is a watermark. An earlier
scan’s attributed retirement rules that location out. Retirement by
the same or a later scan can be valid. Compare the latest sources
and active inventory in session order. A location proven live through
a later start sets a lower bound on that start’s watermark.

#1402 traces inherited verification through prior listings and omissions.
The latest listing alone cannot show a change reversed before relisting.
Date the index per root by the earliest scoped session, surviving
reference or retained direct proof, including batch order. Trace
unchanged listings to the original publication. A full walk may skip
unread paths. An attributed retirement proves absence and its epoch
must fit between surrounding starts. A later delivery alone cannot
disprove earlier publication. Check before request counts or writes.

#1395 checks a hold at the scan that could have acquired it. A first
listing holds a conflicting live size and leaves a matching size alone.
A changed listing, reappearance or first omission can acquire a new ID.
An unchanged listing or unpublished full sighting can carry an old one
through a move, retirement or later delivery. Reject contradictions
before counts and writes. Keep ambiguous pre-index history compatible.

#1391 publishes groups, checks overlap and
preserves revision history and eligibility. The current protocol has no
producer for these pages. #1354 owns authenticated delivery.

## Context

A primary can appear before the walker finds a stronger match for its
sidecars in another directory. Selecting a single file currently costs
a whole walk, about 90 seconds on the library in [#1328](https://github.com/randomparity/voom-v2/issues/1328).

## Decision

Use the session ID and primary locator to identify a group. Reference
the existing primary observation and store an ordered list of typed
sidecar facts. Stage nonempty groups separately from sightings. Only
a complete inventory can install current references, including explicit
empty lists. Preserve prior groups as historical metadata.

A saved group describes the completed inventory. Re-inventory can
reassign a subtitle to a stronger match. A later incomplete inventory
cannot establish membership. Changed facts withhold the affected live
address from new policy inputs. A protected replacement can produce
a full observation without a publication. A matching inventory must
then withhold the old version until verification publishes again.

## Consequences

Back up SQLite before applying migration 0060 (physical 22) with
`voom init`. Deploy compatible readers together. Restore the backup
for rollback. #1328 prepares the schema and validates prior proof. Protocol 18 listings still carry
only primary sightings. #1366 will add atomic staging and grouped
completion. #1354 will bind grouped inventory sessions to
leases and deliver the groups and tally. #1353 will use saved groups
for direct verification. Selection still walks the root. Only full
scans can retire absent verified locations.

## Considered & rejected

- **Keep primary sightings only.** verified: #1327 requires durable associations for completed inventories.
- **Group by directory.** verified: #1328 assigns a sidecar in B to a primary in A.
- **Backfill empty groups.** judgment: an earlier inventory could have skipped every sidecar.
- **Publish as each group arrives.** judgment: a later conflict could expose only part of a walk.
