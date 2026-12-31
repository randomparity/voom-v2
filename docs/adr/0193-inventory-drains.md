# 0193 — Check inventory evidence before reporting verification

## Status

Proposed. Extends [ADR 0192](0192-verification-requests.md).

## Context

Operators need to know which groups still require a read. A later
inventory can carry forward an earlier publication. A full discovery
can precede a replacement, and a processed batch can include a protected
location that was never published.

## Decision

Bind retained verification times to their publishing session. Use the
same checked entry for current selection, listing and coverage. Check
batch positions, the path through later sightings and the group link
before classification. Pinned evidence and linked attempts share a
checked read of the original lease, group and digest. Historical reads
and reports require named sidecar facts with valid locators and sizes.
Keep request progress separate from publication.

This is the reporting phase of #1338. Explicit drains, budgets, oversize
diagnostics and scheduling belong to #1463. No report starts a read.

## Consequences

Upgrade binaries before applying migration 0068 with `voom init`.
Back up the catalog first. Restore the backup and old binaries to roll
back. The migration identifies a source for existing timestamps. It
cannot create proof for a catalog predating inventory indexing.

A report may read multiple catalog pages. Pending bytes estimate the
logical reads for one attempt. Tool reads and physical traffic can vary.

## Considered & rejected

- **Treat a timestamp as proof.** verified: the fourth review recorded
  in [#1338](https://github.com/randomparity/voom-v2/issues/1338#issuecomment-8253452463)
  confirmed the need for a checked reader. A timestamp has no group linkage.
- **Reverify while listing.** verified: #1329 requires on-demand work.
- **Separate membership rules for reporting.** judgment: divergence
  would make selection hard to explain to operators.
