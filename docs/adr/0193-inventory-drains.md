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

> Amendment for #1473. Check retired files at the original address
> from the publisher or first discovery through the latest local scan.
> A retirement must match its full walk and exclude observed primaries
> and named sidecars. Check sidecar structure before matching paths.
> A missing locator blocks all retirement through SQL NULL in
> `COMPLETION_CANDIDATES_SQL`. Date each retiree’s visits at earlier
> starts. Two files cannot occupy one path at the same time. Share
> these checks between listing and selection. #1476 covers omissions,
> surviving files and missing holds. #1475 covers held destinations.
>
> **Start checking each file after the previous retirement.**
> verified: this drops an earlier arrival that used the last move.
> See `inventory_projection_retirement_checks_an_arrival_before_the_previous_page_ended`.

> Amendment for #1476. Check the live lookup at the first possible
> readable omission for a missing movie. Later omissions leave it alone.
> An unread path preserves verification. A survivor within the full walk’s
> retirement watermark needs sidecar or primary protection. When a matching
> relist needs a readable gap, count the cost of arriving after that gap
> together with later moves. Keep earlier viable holds and independent
> changes. Impossible histories stop listing and selection before queuing.
>
> **Count only moves after lookup.** verified: the
> [two-move example](https://github.com/randomparity/voom-v2/issues/1473#issuecomment-8297602440)
> also needs a move into the path. Charging that move for an unrelated
> discovery change would incorrectly rule out an unread walk.

> Amendment for #1475. Check an attributed retirement at the held
> file’s final root and path even when a full sighting carries the hold.
> Require a unique retiree there, matching full completion, count and
> watermark, and respect observed primaries and named sidecars even
> without an inventory entry. Share the retiring root’s earlier starts
> and the address’s later retirements across a page. Reject an unmoved
> successor already allocated by that retirement. A later move can fit.
>
> **Use only the retiring watermark for successors.** verified: the
> [falling watermark example](https://github.com/randomparity/voom-v2/issues/1473#issuecomment-8295486151)
> shows that an earlier mark of 3 proves allocation of location 2
> despite the drop to 1. The retiring walk’s own mark still bounds
> which files it can retire.

> Amendment for #1464. Listing and coverage share one checked entry
> projection. Count published evidence independently of the latest
> request. Include its retry history. Price outstanding reads from
> current groups, including queued refreshes, and keep estimates
> separate from measured usage. Apply filters before pagination.
> These catalog reads grant no authority to access media.
>
> **Use only request outcomes.** verified: [#1464](https://github.com/randomparity/voom-v2/issues/1464)
> describes failure after publication. A failed request can leave
> the movie verified.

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
