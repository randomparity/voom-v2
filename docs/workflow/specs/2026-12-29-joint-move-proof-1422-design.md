# Joint omission and movement proof (#1422)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

C1 extends the store's existing completion proof under
[ADR 0188](../../adr/0188-inventory-membership.md). A path's eligible
statements can have holes. Keep the actual choices from the gap check
through the final per-location movement check. Empty holds still need
only a possible lookup. Keep the acquisition and retirement readers,
the #1402 indexing boundary and the #1409 fixed visits and witnesses.

Reserve retirement and departures from non-destination addresses as
before. Consider paying for departure from the destination, or saving
it by ending there. To save it, restrict lookups to the destination
bound and disallow a subsequent forced trip. For a missing destination
consider each eligible statement as that bound and reserve it for
that path. Batch lookups precede omissions within a scan.

Group visits by the most recent lower start on this root. A change
of group costs one extra move. Thus charge each occupied group once,
refunding one if the earliest group starts by the first required
presence bound. A fixed lookup requires its group. Preserve #1409's
terminal witness rule. A witness before the first lookup with no
lower start after the bound need not establish presence. Test that
case separately by excluding lookups through the witness.

A statement can match one eligible path. Try the statements from
required groups first, augmenting along alternating paths. Extend
the matching with remaining statements in time order. Each prefix
then has maximum cardinality since adding one statement increases
capacity by at most one. This minimizes the number of additional
individual statements and prefers an early one for the refund.
Paying individually is safe but can overcharge a group used twice.
Also try prepaying optional groups of at least two statements, then
offer their statements alongside the required groups. An optimal
history occurs in this search by prepaying its multiply used groups.
Charging an unused group cannot make the total cheaper, even if
it earns the refund.

## Work and validation

C3 retains the 20-path, 40-walk #1409 count and SQLite scaling
checks. Count matching edges and group search on generated overlapping
cases too. For one held ID with N missing paths, S statements and E eligible
edges, a matching
takes O(S(N+E)) work. Stop extending at N matches. There are
at most 2(S+2) destination and witness cases. In each, try subsets
of G optional groups with multiple statements. Force groups offering
the only choices for a path. For equal groups (same early status and
eligible path lists), try each multiplicity once. For classes with
counts c, at most the product of (c+1) distinct choices remain,
bounded by 2^G. The iterative search visits at most twice that many
nodes including backtracking. G is at most S/2 and zero for
single-statement trips. Prune by remaining capacity and stop opening
a group that adds fewer than two matches. Adding other groups can
only decrease its marginal contribution, and one extra statement
can be paid individually. Use iterative search with
linear auxiliary storage in the graph and fixed visits.

This bound can grow exponentially for heterogeneous groups. Even
three singleton offers per group can encode a choice of triples.
A named sidecar can identify a different eligible path on each
higher-mark walk and an interrupted lower start can separate groups.
Covering 3k paths in k groups then needs disjoint triples. A greedy
choice can destroy that cover. Avoid enumerating path permutations
or cutting off a feasible solution.

C1 and C2 reproduce #1416 review 3 finding 3.1 in isolated SQLite
fixtures, reversing page order. Require epoch 4 and reject 3 before
count conflict or writes. Check both requested counts and durable
state after the caller commits. Compare small generated cases against
direct assignment, including nested choices, fixed visits, both
orders of two paths and returns.

## Failure model

- **Actors and deployments** — Control-plane inventory completion
  on SQLite including upgraded and interrupted histories.
- **Invariants and assets at stake** — Distinct eligible statements,
  move budget, writer availability, durable references and error order.
- **Accepted failure classes** — Ambiguous histories need one feasible
  explanation. Work under the writer can increase with genuinely
  different conflicting groups for one location. The reader has no durable assignment to consult.
- **Covered elsewhere** — #1416 path evidence, #1407 movement evidence,
  #1423 indexing and carried history, #1391 group publication.

## Threat model

The existing caller supplies a transaction over untrusted SQLite
data. No new or widened input. Keep checked decoding and report
inconsistent evidence as a database error. A coherent rewrite with
a feasible explanation cannot be distinguished. Metadata grants
no permission to operate on media.
