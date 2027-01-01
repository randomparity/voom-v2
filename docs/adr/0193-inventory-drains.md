# 0193 — Record inventory publishers and validate current selection

## Status

Proposed. Extends [ADR 0192](0192-verification-requests.md).

> Amendment for #1465. Listing and selection check the direct
> publication and the selected group eligible at admission, even
> if newer inventory has cleared verification. The separate question
> of whether intervening walks explain retention or clearance,
> including relists and location holds, belongs to #1467. This
> supersedes the issue assignment in Consequences below.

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
