# Share one SQLite pool between HealthPlane and ControlPlane in voom-api (#1039)

## Problem and authority

`voom-api` startup calls `HealthPlane::open` and `ControlPlane::open`, each of which
calls `voom_store::connect`, so one process holds two pools (up to 16 connections)
against one database. Frozen authority: issue #1039 WORK:SCOPE token `q1039-1151b623`.
`StorePool` adoption is excluded (owner: the #1000 chain).

## Design

- Add `HealthPlane::from_pool(pool: SqlitePool) -> Self` in `voom-control-plane`.
  `HealthPlane::open` keeps its signature and now delegates to it, so the CLI and tests
  are unchanged.
- `voom-api` `main` calls `voom_store::connect` once, builds
  `HealthPlane::from_pool(pool.clone())`, then `ControlPlane::open_with_pool(pool,
  Arc::new(SystemClock))`. `voom-store` becomes a regular `voom-api` dependency.
- `HealthPlane::health` still probes the schema on every call, so `Uninitialized`,
  `Partial`, `TooNew` and `Dirty` remain reportable.
- Startup diagnostics keep their operations, codes and text: a `connect` failure maps to
  `open_health_database`, an `open_with_pool` failure to `open_control_plane_database`,
  both through `database_diagnostic`.

## Failure model

A `ControlPlane` open failure on a non-`Current` schema still aborts startup, as before.
`/health` on the shared pool sees schema changes made after startup because the probe
runs per request; a slow `/health` probe can now contend with control-plane work for the
shared pool's connections, which is the intended single-pool behavior.

## Success

- A route test shows `/health` flips from 200 `current` to 503 `DB_SCHEMA_TOO_NEW` after a
  migration row is inserted through a pool shared with the `HealthPlane`.
- Existing `voom-api` and `voom-control-plane` tests pass; no startup diagnostic changes.
