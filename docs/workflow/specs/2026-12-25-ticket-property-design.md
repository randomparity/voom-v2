# Ticket and lease properties (#584)

## Problem

Example tests leave combinations of retry, expiry and dependency timing unexplored.

## Scope

Extend the store's tickets integration binary with one bounded proptest suite.
Each case uses a fresh on-disk database and the existing worker fixture.
A small independent model selects legal repository calls from generated choices,
including ticket creation, dependency links, readiness, acquisition, heartbeat,
success, WorkerCrash, terminal MalformedMedia, expiry sweeps and forced release.
Shrinking preserves trace prerequisites. Ownership and callers stay unchanged.

Drive ManualClock around lease and retry deadlines with deterministic jitter.
Check early and on-time acquisition. Expire strictly overdue leases. Requeue on
WorkerCrash or expiry with attempts left. Cover forced requeue and terminal release.

### Failure model

- Actors and deployments include developers and CI running the store tests locally.
- Invariants at stake include legal transitions, retry budgets, lease exclusivity,
  row versions and absorbing terminal states.
- Accepted failures include missed sequences because default CI samples a bounded set.
- Other owners cover contention (#578), distributed stress and scheduling (#581, #582)
  and disk exhaustion (#583).

### Threat model

- Adding proptest widens the existing registry-to-test-build trust boundary.
  No new production input or trust boundary exists.
- Developers and CI trust reviewed dependencies. Upstream publishers control crate code.
- Limit features, review the graph and use lockfile checksums, audit and deny.
  Only rand_core@0.10.1 bypasses duplicate detection for this change. The exception
  applies workspace-wide. Remove it when the proptest and workspace graphs converge.
- Malicious upstream code can still run during testing. Supply-chain isolation is
  outside this test change and remains a build environment responsibility.

## Success

After each operation, compare persisted tickets and leases with the model.
Check expected states, monotone attempts within each budget, strictly increasing
epochs on mutated rows, at most one held lease per ticket and stable terminal
tickets, including later readiness probes. Fail on unexpected repository errors.

## Validation

- Mode: focused-test. The generated transitions and invariants in
  `ticket_property` must fail if expiry includes the exact deadline. Probe a dependent
  before and after prerequisite success and expect Pending then Ready with a newer epoch.
  Restore the guard and run `cargo test -p voom-store --test tickets ticket_property`.
  Confirm default `just ci` exercises the suite in roughly ten seconds or less.
- Mode: focused-test. Check the dev dependency with
  `cargo tree -p voom-store --edges normal,build --locked` and
  `cargo tree -p voom-store --edges dev --locked`.
  A production inclusion or missing dev edge fails this check.
  Verify current stable and explain the dependency in the PR.
- Mode: focused-test. `just deny` rejects the rand_core duplicate before the
  exception. Verify it passes with that exact exception and no other policy edits.
