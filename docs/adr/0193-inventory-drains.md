# 0193 — Record inventory publishers and validate current selection

## Status

Proposed. Extends [ADR 0192](0192-verification-requests.md).

> Amendment for #1465. Listing and selection check the direct
> publication and linked dispatch, even when later inventory has
> cleared verification. A request-linked full publisher requires
> its unique ticket lease. #1468 owns historical assignment and
> eligibility at admission, including prior observation counts.
> #1467 owns inheritance across subsequent walks and relists,
> holds and retirement. This supersedes the issue assignment below.

> Amendment for #1468. A selected publication must match its original
> inventory at admission, even after replacement. Earlier sightings on
> that revision must be valid repeat selections with one physical
> observation apiece. A later repeat cannot repair a broken assignment.

> Amendment for #1467. Listing and waiting selection check continuity
> through intervening walks even after proof clears. Check earlier
> session terminality, verification targets, accepted batch coverage
> and changes in discovery or membership. Share batch position checks
> within a page while validating each primary. Contradictory history
> stops selection before it writes a request or event.
> #1471 separately checks location holds, survivor
> protection and retirement history.
>
> **Keep only the direct check.** verified: the publisher and latest
> discovery can agree across an omission that cleared proof. See
> `inventory_projection_cannot_be_restored_across_an_omission`. Detecting
> this requires reading intervening walks in the same transaction.

> Amendment for #1471. Track which active relist could have acquired
> the held file. Compare adjacent discoveries and groups, allowing an
> equal-size legacy file to remain unheld on first insertion. A changed
> group repeats the lookup. Later verification starts can constrain when
> the file arrived. Bound the held file and the live occupant separately.
> After a required arrival uses the last move, an exact local start
> fixes the live address. A single departure can rule out new local lookups
> while leaving an earlier hold intact. #1473 owns omission feasibility,
> missing entries, survivor protection and retirement validation.
>
> **Check only the final sighting.** A matching relist can retain the
> lookup made when a group changed. See the writer in
> `sessions/membership.rs` and the earlier-lookup regression
> `inventory_projection_verification_excludes_an_earlier_acquisition`.

> Amendment for #1473. A readable full omission can explain a
> matching relist only if the file it requires could survive. A later
> rename can use up the only move. An unread path preserves the entry.
> For a missing entry, check the first feasible lookup after retirement.
> Apply the same arrival cost to live, held and retiring files at
> the original address. A later retirement cannot erase an exact
> arrival that spent the last move before the first omission.
> After acquisition, count moves on one possible route. An exact
> return to the root can leave no moves for a later rename.
> #1475 covers held files at their final address. Impossible history
> stops both readers before a waiting request or event can be written.
>
> **Treat each full omission as optional without checking survival.**
> verified: the [#1471 example](https://github.com/randomparity/voom-v2/issues/1471#issuecomment-8290863975)
> requires both a surviving unprotected file and a readable omission.
> The completion writer retires the file before the missing lookup.

## Context

Operators can select a movie while another request occupies the root.
Admission may happen later. A conflicting current group must be caught
before committing even a waiting request and its event.

## Decision

Pair each retained verification time with a reference to its publishing
session. Preserve both through an unchanged inventory and clear them
together. Migration 0068 backfills the latest direct sighting only for
an existing timestamp. The reference identifies a candidate for later
validation. It does not establish publication by itself.

Share present membership checks between listing and selection. Check
the last sighting, current group, saved assignment, root owner and
available ticket identities. An ended lease can still identify the
ticket. A pinned verification can predate requests.

## Consequences

Deploy matching binaries before applying migration 0068 with `voom init`.
Back up the catalog first. Restore the backup and old binaries to roll
back. A contradictory current entry can stop listing or selection.
The CLI shape, authority to read bytes and admission policy stay unchanged.

This phase covers current selection. #1465 checks historical publication,
inheritance, chronology and legacy evidence. #1464 adds reporting and
filters. #1463 adds scheduling and root limits.

## Considered & rejected

- **Check only at admission.** verified: ADR 0192 permits waiting requests.
- **Publish from inventory metadata.** verified: #1329 requires explicit reads.
- **Separate membership rules for listing.** judgment: divergence
  would make selection hard to explain to operators.
