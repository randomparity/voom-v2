# ControlPlane repository views (#1028)

Light spec. Scope: `crates/voom-control-plane`; no ADR, no migration.

## Problem

`ControlPlane` stored a `StorePool` plus 31 `Sqlite*Repo` fields, each a wrapper
over a clone of that same pool, built one by one in `new_unchecked` and listed
one by one in the hand-written `Debug` impl.

## Design

`ControlPlane` keeps only the pool, clock, RNG, local node id and publication
wake. A `repo_views!` macro in `lib.rs` generates one accessor per repository
that builds the view on demand: `Sqlite*Repo::new(self.pool.clone())`.

Owned view versus borrowed view: the repositories own a `StorePool` by value and
every caller already treats them as owned handles (they are passed to helpers
and held across awaits). A borrowed view would need a lifetime on all 31
repository types in `voom-store` and on every signature that stores one. A
`StorePool` clone is a reference-count increment, so an owned view costs one
atomic increment per call. The owned view is chosen; no `voom-store` change.

Names: accessors keep the former field names, so call sites change from
`self.jobs.x()` to `self.jobs().x()`. Two names already belong to public use
cases (`scan_sessions`, `scheduler_decisions`), so their views are
`scan_session_repo` and `scheduler_decision_repo`.

The eleven repositories that integration tests read through public
`#[cfg(any(test, feature = "test"))]` accessors stay public under the same cfg
and become crate-private otherwise. They now return the view by value instead of
`&Repo`.

`audio_extract_operations` and `audio_synthesis_operations` were stored but read
only by `Debug`; they get no accessor.

## Failure model

- Behavior: no change; the views are the same repositories over the same pool.
- Risk: a call site that relied on a long-lived `&Repo` borrow now holds a
  temporary. The compiler rejects any dangling borrow, so none can ship.
- Debug output drops the per-repository entries (they only repeated the pool).

## Verification

`just lint`, workspace tests, `just ci`.

## Inventory

`lib.rs` plus mechanical accessor call-site edits in `voom-control-plane`
sources and tests; `voom-store/tests` take `&cp.workers()` where a helper wants
a reference.
