# Check the held movie’s final retirement (#1475)

## Problem

Operators need credible history when inspecting or resuming verification
(#1327). A full sighting can keep an existing hold even after the file
moved and retired elsewhere. The original path’s history cannot prove
that retirement. Check the destination even without an inventory row.

## Global Constraints

Keep SQL in voom-store and retain the caller’s transaction and typed IDs.
Leave publication, owner-only byte access and durable scheduling unchanged.
Use generated fixtures only. Keep Rust 1.95.0, Tokio, SQLx and SQLite.

## Decision

- C1. After publication validation in the shared entry reader, check
  the held location’s attributed retirement independently of acquisition.
  Require the same rooted address and ID, a unique retiree at that
  address in a successful full walk on that root, a matching instant,
  sufficient epoch for retirement and final displacement, correct totals
  and a retiring watermark covering the file. Reject observed primaries
  and names protected by walk-wide sidecar evidence including SQL NULL.
  Preserve holds without an attributed end and the original replay.
- C2. Read starts on the retiring root through that walk inclusive, in
  scan ID order. Use the existing checked watermark reader before
  ignoring unstarted sessions. Include verification and interrupted
  starts. A watermark proves allocation through that ID even if a
  later mark falls after an undated retirement. Compare this running
  maximum to the live and later retired occupants at the exact address.
  An unmoved occupant already allocated by that point conflicts. A
  movement increment allows arrival after retirement. Earlier retirees
  cannot conflict on this basis. Do not order transfers across roots.
- C3. Share per-root prefixes within a page, keeping the maximum as
  of each end. Share indexed per-address successor ranges in descending
  scan order and retain suffix minima for stationary retirees. Query
  only strictly later retirements. Bound each SQL page and keep the
  caches within the reader’s snapshot. Replaying the same prefix or
  successor suffix per hold would multiply work at a reused destination.
  The all-scope start query scans session IDs once per distinct
  destination root. Pages spanning many roots can revisit unrelated
  sessions because the walk index excludes verification.

## Success

- C1–C3. Busy-root selection and listing return database errors on
  contradictions before classification, without changing request or
  event counts. Valid transfers before and during a sighting, renames,
  carried holds, earlier retirements and late moves remain readable.
- Exercise live and later retirees under falling marks, successors
  spanning SQL pages, repeated-address work growth and the generated
  5,463-entry membership fixture. Explain the evidence in ADR 0193
  and the operator runbook.

## Failure model

- Actors and deployments. Local operators listing or requesting
  verification against the same SQLite catalog while the root is busy.
- Invariants and assets at stake. Consistent inventory and retirement
  evidence, request and event atomicity, bounded repeated reads.
- Accepted failure classes. Movement times and undated ends can be
  indeterminate. Preserve plausible arrivals where records do not
  establish overlap. Assess each held destination independently.
- Covered elsewhere. Original-address survival, movement and acquisition
  (#1473, #1476, #1471), publication and scheduling (#1465, #1463).

## Threat model

- Boundary inventory. No new interface. Both readers consume additional
  persisted scan, location and sidecar evidence within their transaction.
- Actor model. Trust the transaction boundary. Treat stored data as
  potentially corrupted even under a trusted local operator.
- Controls. Bound parameters, checked IDs, validated starts, addresses,
  times and counters, indexed seeks and shared pages. Return a database
  error without exposing the raw malformed evidence.
- Out of scope. A coherently rewritten catalog cannot be authenticated
  from its own metadata. This check grants no media operation.
