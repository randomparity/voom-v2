# ADR 0186 — Discard stale disk connections after rollback

## Status

Accepted (2026-12-26)

## Context

When the WAL runs out of space during a ticket update, SQLite can roll back the
transaction itself. In #583 the commit returned `SQLITE_FULL` and the pending
ticket survived. SQLx 0.8.6 still counted an open transaction on that connection.
Reusing it for `BEGIN IMMEDIATE` failed at the driver even after space was freed.
A retry on another connection could hide the failure.

## Decision

For on-disk databases, the store checks a pooled connection before lending it
again. After the pool's normal ping, which lets queued rollback finish, discard
a connection only if SQLx still reports an open transaction and SQLite reports
a file for the main database. URL spelling alone can miss a memory URI.
Keep the connection if file backing cannot be confirmed. Leave memory pools
alone because closing the last connection drops the database (ADR 0087).

The failed operation returns its database error. Once space is available, a
caller can retry the ticket update through the same pool.

## Consequences

Healthy checkouts need a driver state check and no extra SQL. A stale connection
costs a replacement. Reopening the whole pool would interrupt unrelated work.
The store does not replay failed writes or promise progress while the disk is full.
The transaction opener safeguards in ADR 0087 still apply.

## Considered & rejected

- **Leave checkout unchanged.** verified: running `just test-enospc` with the new
  fixture against 2abc533e on Linux arm64 with SQLx 0.8.6 returned
  `InvalidSavePointStatement` on retry with the other seven pool slots held.
- **Reopen the database on each failed write.** judgment: callers should not
  have to replace a shared pool to recover one connection.
- **Discard on release for every pool.** verified: the experiment in ADR 0087,
  “Considered & rejected”, lost the database in a single-connection memory pool.
