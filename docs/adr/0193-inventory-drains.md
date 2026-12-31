# 0193 — Validate inventory proof and selection

## Status

Proposed. Extends [ADR 0192](0192-verification-requests.md).

## Context

Operators need to know which groups still require a read. A later
inventory can carry forward an earlier publication. A full discovery
can precede a replacement, and a processed batch can include a protected
location that was never published.

## Decision

Bind retained verification times to their publishing session. Use the
same checked entry for current selection and listing. Check
batch positions, the path through later sightings and the group link
before classification. Pinned evidence and linked attempts share a
checked read of the original lease, group and digest. Historical reads
require named sidecar facts with valid locators and sizes.
Keep request progress separate from publication.

Validate usable current groups and any prior assignment before
queuing, even after a failed attempt with no batch. An intermediate bound
inventory can support inherited proof only with a surviving lease
and matching group. Preserve unbound legacy history without groups.

Require nondecreasing root epochs across the intervening walks.
An epoch advance can clear proof. A reversal is a catalog error even
when proof has already been cleared.

Check every surviving source of ticket identity. A request attempt,
scoped inventory lease or verification pin can supply the ticket.
Require their agreement and check the ticket against its scan.
Migration 0066 pins can survive without a request. An ended lease
can still identify the ticket.

This is the proof phase of #1338. #1464 owns reporting, coverage,
filters and retry diagnostics. #1463 owns scheduling and root limits.

## Consequences

Upgrade binaries before applying migration 0068 with `voom init`.
Back up the catalog first. Restore the backup and old binaries to roll
back. The migration identifies a source for existing timestamps. It
cannot create proof for a catalog predating inventory indexing.

A read can inspect several catalog pages. Detecting damaged proof
can stop selection before a queued request or event is recorded.

## Considered & rejected

- **Treat a timestamp as proof.** verified: the fourth review recorded
  in [#1338](https://github.com/randomparity/voom-v2/issues/1338#issuecomment-8253452463)
  confirmed the need for a checked reader. A timestamp has no group linkage.
- **Reverify while listing.** verified: #1329 requires on-demand work.
- **Separate membership rules for listing.** judgment: divergence
  would make selection hard to explain to operators.
