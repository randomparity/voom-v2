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

#1395 checks the latest inventory acquisition before counts and writes.
A first listing holds a conflicting live size and leaves a matching
size alone. A changed listing acquires the live address regardless of
size. An unmoved occupant rules out a higher ID even when both arrived
during the scan. A hold also proves lower unmoved IDs were present by
that batch’s acceptance. Before proven indexing, immediate acquisitions must
fit one indexing history per root. The writer projects a whole batch.
A batch that requires an index cannot precede or coincide with one
that requires a first listing. Even a locally optional indexed source
must pass the same checks if another hold requires it to be indexed.
A location cannot be acquired twice in one batch. Reuse after a move
or by inheritance remains possible. Keep #1402’s boundary fixed.

#1407 checks movement across all holds on this root. Count the distinct
addresses a held location had to visit and reserve an epoch increment
for retirement. Interrupted starts constrain delivery. Only successful
walks can establish absence. Order acquisition against a retiring scan
only on the same root. Another root can start first and retire the
location after a move. Check each retiring walk against its own root,
owner, incarnation and start watermark, including the retirement of
that mark. Compute retirement totals once per referenced walk.

#1409 assigns missing holds on a location to distinct omission
statements within its move budget. See #1422 for the assignment
when eligibility differs by path.

#1416 checks ordered omission bounds and whether a location could
survive the full walk that supposedly acquired its hold. An unread
path preserves its entry. Explicit protection requires a sidecar
named at that path in that walk. At completion, validate the primary
metadata and the entire sidecar list of the matching observation.
Batch acceptance keeps its existing checks. Sidecar evidence alone
does not prove the primary was published.

#1424 checks indirect protection at the full walk. A distinct
primary asset must have been possible on this root. A lower start
can show a departure. Count enough moves to return, and check each
attributed retirement against its actual destination root before
considering a moved candidate. Read the same checked retirement
totals for primary witnesses and entry history, including walks
before the first listing. Keep hold assignment within its own interval.

- **Check totals only for entry history.** verified: the early walk
  in [#1424 review 6](https://github.com/randomparity/voom-v2/issues/1424#issuecomment-8183642367)
  still witnesses the primary after losing its only retirement link.

- **Treat a bundle as proof.** verified: #1424’s sole film has no distinct primary for the live join in `sessions.rs`. Current roles can change.

#1426 checks the primary destination, including aliases outside inventory.
After the last affordable arrival, a root witness can fix that address.
Keep the first required start distinct from a retirement in its writer.
The previous occupant must have left before that first arrival, even
when protection is tested later. A dated retirement requires the final
address through its writer. Use allocation order only between immobile
occupants and reserve moves for departures and returns.
An undated occupant with one rename left must reach its address
between its last local witness and the next lower start. A primary
that would span that whole interval cannot protect an omission.
Charge any additional round trip needed for protection before deciding
whether a rename is still possible on return.

- **Check only immobile occupants.** verified: [#1424 review 3, finding 3.1](https://github.com/randomparity/voom-v2/issues/1424#issuecomment-8182253778)
  shows an alias spending its only move to enter the root.
- **Clip only later visits.** verified: [#1426 review 4, finding 4.1](https://github.com/randomparity/voom-v2/issues/1426#issuecomment-8188372023)
  shows why the required arrival itself must fit.
- **Check only fixed stays.** verified: [#1426 review 5, finding 5.1](https://github.com/randomparity/voom-v2/issues/1426#issuecomment-8189217180)
  shows a one-move retirement blocked by a proposed primary.

#1431 checks the held film at the lookup address independently of
the distinct-asset primary count. A forced stay can preclude lookup
even after the alias has gone. Reserve moves for later departures and
returns before allowing a delayed arrival. Check the film’s last
rename against the destination’s release and the next excluding start.
A rename must also fit at the lookup address until release. Charge
a late arrival before testing any subsequent rename or round trip.
Keep compatible histories when undated visits can wait.

- **Count distinct assets alone.** verified: [#1426 review 3, finding 3.1](https://github.com/randomparity/voom-v2/issues/1426#issuecomment-8188042782)
  shows a forced alias at the film’s address despite a primary elsewhere.

#1433 requires simultaneous visits at different addresses. A higher
primary ID proves intervening allocations at lookup. Test a paid
arrival after an undated displacement when the budget allows it.
Retain a choice on a different asset after excluding the lookup
address.

- **Count distinct assets without addresses.** verified: the live
  rooted address index in migration 0001 forbids two occupants at the
  same lookup. The prior asset count in `Primaries::protects` at
  `8b823e87` did not exclude that address.

#1435 checks allocation, release and arrival deadlines at both
destinations, including addresses outside inventory. Preserve both
visit orders and earlier releases by higher IDs. A selected primary
proves lower IDs were allocated. Check when those occupants release
before relying on the primary's own arrival. #1437 handles pinned
waiting addresses and the order of the moves between sites.

- **Use only start marks to infer allocation.** verified: the
  [allocation test](https://github.com/randomparity/voom-v2/blob/8e638beed746afcf30f7b1bd3eb9c61a0ba44b09/crates/voom-store/src/repo/scan/sessions_test.rs#L9236-L9286)
  shows primary 3 implies occupant 2 even when the mark is 1.

#1437 requires a feasible first departure. Charge arrival after an
immobile alias displaces an earlier occupant, including allocation
proved only by a higher start. Reserve both moves for a required
departure and return. A return to the same address still separates
two stays. Charge any displacement before that departure separately.
Check waiting sites before dropping alternatives.
A start can release before its own retirement writer. Occupation through
that writer precludes another arrival by then.

- **Check move budgets independently.** verified:
  [the forced swap](https://github.com/randomparity/voom-v2/issues/1433#issuecomment-8199812285)
  cannot satisfy the unique live rooted address index in migration
  0001. Neither location can leave first with one move each.

#1422 requires one matching of paths to eligible omission statements
within the shared movement budget. Visits between excluding starts
can share a trip. Count the return if the destination cannot be
visited last. Try groups of statements together when sharing a trip
could change the outcome. Matching avoids permutations of paths,
though competing groups can still require a search over subsets.

- **Check eligibility and movement separately.** verified:
  [#1416 finding 3.1](https://github.com/randomparity/voom-v2/issues/1416#issuecomment-8176008510)
  shows two walks eligible only for B paying for both A and B.

#1423 checks one indexing history across entries. Begin at the
independent #1402 boundary. Retry earlier batches when the eligible
lookups cannot fit the movement budget, retaining later alternatives.
An unpublished full sighting clears verification but can carry a
hold from before that scan. Validate the prior lookup, including
empty holds, under the same boundary as the other entries. Damage
to the evidence remains a database error before count conflicts.

- **Stop at the first matching paths.** verified:
  [#1416 finding 3.2](https://github.com/randomparity/voom-v2/issues/1416#issuecomment-8176008510)
  requires an earlier origin to end at B on one move.
- **Keep independent first listings.** verified:
  [the shared batch in #1407](https://github.com/randomparity/voom-v2/issues/1407#issuecomment-8165206571)
  shows how one entry proves a hold on the other.

#1391 checks completed inventories before request counts. Check lease
links, authority, accepted observations, group coverage and overlap
once per revision. Start with the successful inventory before the
earliest local start used by the history checks, if one exists.
The latest successful inventory determines current references.
A completed legacy inventory has no groups.

#1451 checks historical changes against the preceding completed
inventory and intervening direct sightings. A change can explain a
hold acquired at completion and rules out inherited verification.
An interrupted stage must match its accepted observation even when
a later scan has replaced that observation as the current source.
It cannot establish membership. Check referenced batches together
across direct, ordinary and interrupted sightings. Order the starts
used by a comparison even if a change ends inheritance.

- **Order only the completed and direct sources.** verified:
  [#1451 review 2](https://github.com/randomparity/voom-v2/issues/1451#issuecomment-8223668790)
  shows how an interrupted sighting between them can hide an epoch
  reversal.

- **Accept a direct sighting based on its path alone.** verified:
  [#1391 finding 11.1](https://github.com/randomparity/voom-v2/issues/1391#issuecomment-8220999469)
  identifies a full scan retaining inventory groups. Check the session
  for a binding or surviving groups, including those on sibling paths.
- **Keep separate batch checks.** verified:
  [#1391 review 10](https://github.com/randomparity/voom-v2/issues/1391#issuecomment-8220480376)
  identifies cumulative counts that contradict other sightings.

#1450 adds counted completion to the store. A bound inventory must
declare the number of nonempty groups, including zero. Supply an
empty list for each unstaged primary at completion. Install references,
changed holds, omissions and success inside one savepoint. A caller
can commit a rejection without exposing partial publication. A later
inventory without a binding clears current references and supplies
no groups. Earlier groups remain historical.

Deploy the checked readers and writer together before enabling
authenticated delivery in #1354. Until then, existing callers send
no tally. Use `voom init` for the binary’s current schema. This writer
uses the tables from 0060 and adds no migration. Stop grouped delivery
before rolling back and restore the pre-rollout backup if returning
to a writer that cannot maintain membership.

#1354 enables authenticated delivery. Use worker protocol 23 on
the CLI, API, agents, workers and custom scorers together. Before an
upgrade or downgrade, stop creating tickets and drain or explicitly
resolve unfinished media work per the [release procedure](../release-process.md).
The stored media dispatch schema follows the protocol version.
Inventory streams metadata sightings
before nonempty groups and sends an explicit final group count, even
when zero. A fresh page needs the running session's original live scan
lease. Record lookup and lease rejections for exact retries. A database
error rolls back the reservation. A changed request needs a new key.
Only successful counted completion installs membership. Stop or cancel
older inventory sessions before upgrading. Selection still walks the root.

#1353 replaces the verification walk. Its deployment steps supersede
the earlier protocol and selection instructions. Drain outstanding
work before changing versions. Back up SQLite and apply 0066
(physical 26) with `voom init`. Deploy protocol 24 across CLI, API,
agents, workers and custom scorers. Restore the backup to roll back.
Re-inventory legacy roots before selecting.

Pin the completed inventory and ticket during admission. Bind the
original owner lease at authenticated start. Keep these links separate
from the inventory-only lease in migration 0060. Preserve earlier
sessions and membership history. A newer inventory attempt or a later
full sighting of the selected path requires a completed re-inventory.
Otherwise the saved assignment stands until re-inventory, including
when a stronger match has appeared on disk.

Record one digest per completed inventory and primary on first
selection. Every verification references that pair. The assignment
survives a failed start or an attempt with no accepted batch.
Index attempts by the same pair so selecting one movie never
requires reading the other movies' attempts.

Check the named group on the owner before hashing and again after
probing, without directory enumeration. Recheck root and read access
before sending evidence. Fence batch publication on the revision,
lease and member facts. Only full scans retire absent locations.

- **Walk to refresh the selection.** verified: #1353 requires zero
  targeted directory reads.
- **Copy the group into the ticket.** judgment: a second durable
  copy adds another source to reconcile with the revision at publication.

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
