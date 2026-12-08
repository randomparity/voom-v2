# In-process wake for PendingMedia::wait design

## Problem

`PendingMedia::wait` (`crates/voom-control-plane/src/artifact/publication/mod.rs`) re-reads the
database every 50 ms while an owner-media completion waits for its commit records to publish,
opening a read transaction and running `1 + 3 * commits.len()` queries per tick, even when the
publishing transaction ran in the same process (issue #1040).

## Scope

Criteria (all from issue #1040 unless noted):

- C1: `ControlPlane` signals an in-process wake when commit records, commit intents or the replay
  record that `wait` reads change; `wait` re-checks on that wake.
- C2: a fallback poll stays, with its interval a named constant stated in the PR.
- C3: outcome, error mapping and replay semantics of `wait` are unchanged.
- C4: the notifier opens no transaction; a wake never holds one.
- C5 (dispatch): tests decide wake-up by an event, never by timing; a missed notify still resolves
  through the fallback; no lost wakeup between registering a waiter and publishing.

Design: a new sibling `publication/wake.rs` owns `PublicationWake` (a `tokio::sync::watch`
channel of `()` behind an `Arc`, one per `ControlPlane`, shared by clones), the constant
`FALLBACK_POLL` (1 s), and `next_check`, which races `changed()` against the fallback sleep and
returns `WakeReason::{Notified, Fallback}`. `ControlPlane::commit_and_wake(tx)` commits, then
notifies after the transaction is gone. `wait` subscribes before its first read, re-reads, and
calls `next_check` between reads. Every commit of an outermost transaction in
`artifact/commit/{intent,recovery}.rs` uses `commit_and_wake` instead of `commit_tx`
(deliberately blanket: a spurious wake costs one read, per-site reasoning costs missed wakes).
Savepoint commits (`begin_savepoint`) stay `commit_tx`: the outer transaction is not yet durable,
so notifying there would wake a waiter that cannot see the change. `store_case_error` and
`prepare.rs` stay on `commit_tx`. No other module changes. Ownership: the wake lives beside its only consumer;
no caller migration or obsolete path beyond the replaced `commit_tx` calls and the 50 ms sleep.

Exclusions (operator-approved): removing the fallback poll; any cross-process wake.

### Failure model

- Actors and deployments: one control-plane process serving node-agent HTTP completions against a
  local SQLite file, and recovery/commit-outcome handlers in that same process; another process
  may share the file (CLI recovery).
- Invariants: `wait` returns the persisted replay or a stop/lease error exactly as before; a wake
  never replaces the read, it only schedules it, so state is always judged from a fresh snapshot.
- Accepted: a wake lost because another process or a non-instrumented writer changed state
  (lease expiry, in-process lease release/failure) is bounded by `FALLBACK_POLL` latency, so
  those wait exits move from at most 50 ms to at most 1 s (stated in the PR); spurious wakes cost one
  extra read; the sender cannot close while `ControlPlane` is alive, and a closed channel degrades
  to fallback sleeping.
- Covered elsewhere: transaction-mode choices stay with `voom_store::tx` (ADR 0086); SQLite
  locking stays with the store.

## Success

- S1 (C1,C5): a waiter subscribed before a notify observes it as `Notified` even if the notify
  precedes the `next_check` call; no timing is asserted.
- S2 (C2,C5): with no notify, `next_check` returns `Fallback`; `wait` completes through the
  fallback when a writer changes state without notifying (cross-process model).
- S3 (C1,C3): `wait` returns the same replay/error results as today on the existing wait tests.
- S4 (C4): `notify` is synchronous and takes no pool or transaction.

## Validation

- focused-test (S1, S2): `wake_test.rs` under paused time with no database types:
  `notify_before_wait_is_not_lost`, `missed_notify_resolves_by_fallback`; red before `wake.rs`
  exists; `cargo test -p voom-control-plane publication::wake`.
- focused-test (S2, S3): `mod_test.rs` `waiter_resolves_state_change_made_without_notify` on real
  time with an injected short interval; existing `waiter_*` tests keep passing.
- focused-test (C1,C5): `mod_test.rs` `waiter_resolves_on_in_process_wake`: `wait_with_fallback`
  with a one-hour fallback on real time; a writer commits the replay through `commit_and_wake`
  and `wait` returns it. It fails (outer timeout, a failure bound only) if the wake is dropped or
  subscribed late. Notify-after-commit ordering is held by `commit_and_wake`'s two-line body and
  review; a race-free test for it does not exist.
- task-test-not-applicable (replacing `commit_tx` at call sites): the substitution is covered by
  the C1 test and the existing commit-intent suites; no site-specific contract differs.
