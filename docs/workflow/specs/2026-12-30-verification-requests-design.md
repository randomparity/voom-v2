# Durable request storage (#1337)

## Scope

Implement the storage phase of [ADR 0192](../../adr/0192-verification-requests.md).
Issue #1458 owns owner rejection ordering. Issue #1459 owns all runtime
activation including admission, recovery, cancellation, traversal order,
publication checks, CLI, operator guidance, replay and acceptance.
Grouping belongs to #1328, drains and budgets to #1338 and measurement
experiments to #1330.

## Global Constraints

Rust 1.95.0. Use existing workspace dependencies and protocol 24. Keep SQLite in
voom-store and execution policy in voom-control-plane. Keep domain IDs
typed and use the caller's transaction. Test with generated fixtures only.

## Stored facts

- Migration 0067 at physical version 27 installs requests and attempts
  without any backfill. Preserve the single active session per root.
  Partial unique indexes distinguish outstanding selections from
  terminal history. A traversal has no entry, revision or dependency.
  A file request identifies its primary on the same root. Its key uses
  the inventory revision or, only without one, a blocking full walk.
- A revision names an inventory on the same root. It must have succeeded
  unless it is itself the dependency of a request without an attempt.
  A full walk can never supply a pin. A later walk may gate a retry.
  Its result cannot invalidate the earlier interrupted attempt.
- A strict event payload uses typed request, root, optional session and
  ticket IDs and a request status. The event records a fact. This phase
  emits no lifecycle events and starts no work.

## Checked history

Read a consistent history by request or linked session. An unknown user
selector returns NOT_FOUND. A direct or pre-upgrade session with neither
link returns no request. A broken stored link is a database error,
including a missing parent. Reject discrepancies before returning a
projection. Never mutate a request or reserve replay keys during reads.

1. Match each numbered attempt to the session's reverse link. Check the
   root, scope, timeout and unique routing ticket. Validate the scan kind,
   workflow, operation, rendered session and scope, plan, branch, owner
   and root against the session. These are historical identity fields.
   Current filters, rights and proposed leases remain control-plane
   checks. An unrelated offered lease retains its conflict semantics.
   A linked inventory session has a bound lease exactly when started.
   Check the lease points to its attempt ticket. For each linked
   attempt use a single validator. Check the recorded owner incarnation,
   any high-water location's root, the indexed retirement count against
   attributed locations and the accepted observation ledger. Keep
   unpublished full-scan observations valid. Check interrupted and
   active attempts as well as completed ones.
2. A file attempt needs a completed revision with matching owner and
   root epoch, a matching pin and ticket, and a bound lease if started.
   Read the saved entry's root and locator independently of current
   eligibility so a later inventory cannot erase its history. Check
   the indexed historical sighting and group against the saved digest
   without reading the entire source inventory. Each accepted verification
   observation must match that group under the live comparison, including
   file key, object identity, primary size and time, and ordered sidecar
   locators, roles and sizes. Share the comparison without changing live
   authorization or failure order. Allow at most one accepted primary.
   Success requires one published primary. Empty successful traversals
   remain valid.
3. Waiting has no attempts. Admitted has a requested or running session.
   Report running from the session. Succeeded and failed describe terminal
   attempts. Cancellation can precede admission or accompany a cancelled
   session. Blocked and superseded can precede admission. Only a file
   can be superseded. Preserve terminal reasons.
4. Retry requires one prior verification interrupted before publication.
   The same proof is required for the first of two attempts, and for a
   blocked, superseded or cancelled pending retry. Staleness is explicit.
   For routing loss require a per-attempt origin flag, a failed ticket
   and a session failed with the matching routing reason. Owner rejection
   remains terminal before and after lease settlement. The activation
   writer will set the flag only when failed routing ends a live session.

## Success

Verify upgrade with existing sessions, outstanding uniqueness and fresh
keys after completion. Exercise real SQLite histories from both directions,
including missing links, invalid dependencies, ticket field mismatches,
owner rejection, interrupted predecessors, stale attempts and impossible
success. Exercise a wrong evidence size, absent or mismatched file key
and a retirement count without an attributed location. Repair the generated
rows and verify both selectors return the original identity and outcome.
Keep the existing direct scan contract.

## Failure model

- Actors and deployments
  - Local operators and services sharing SQLite with storage owners.
- Invariants and assets at stake
  - Stable request identity, valid attempt history, no unintended retries,
    no false success and no activation before the next phases.
- Accepted failure classes
  - Reads cannot recover history erased together with its links or detect
    coordinated rewrites that constitute another valid history.
- Covered elsewhere
  - Caller transactions, owner authentication and publication fences
    remain with the control plane. Runtime integration belongs to #1459.

## Threat model

Treat persisted values as untrusted. Check numeric ranges, state and
stored relationships before returning data. Bind query parameters. Keep
access checks in the control plane. No new operator entry point, byte
reader or permission grant is introduced.
