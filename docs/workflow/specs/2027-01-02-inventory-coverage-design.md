# Inspect inventory verification (#1464)

Operators resuming a library scan need to see which movies have evidence
and what the next reads could cost. A request may fail after publication.
Under [ADR 0193](../../adr/0193-inventory-drains.md), use the existing
publication and selection checks for the evidence, and report workflow
progress separately. This serves #1327 without changing admission.

## Global Constraints

Rust 1.95.0, existing tokio and sqlx, SQLite. Keep typed IDs, checked
conversion and the CLI JSON envelope. Preserve the owner byte boundary,
durable tickets, publication checks and existing page APIs. Generated
fixtures only. No schema, dependency or scheduling changes.

## Success

- Expose one root snapshot at a time with `inventory coverage --root` and
  `inventory list --root`. The control plane owns a read transaction and a
  single clock reading. The store reads bounded chunks in entry ID order
  and shares publication checks across chunks within that root snapshot.
- Coverage counts total, verified, pending, missing, stale and ungrouped.
  Verified means current checked evidence including inherited proof.
  Pending means current membership without proof, including active reads.
  Ungrouped excludes missing and stale entries. Counts can overlap.
  Show age in whole seconds on each verified row and the oldest in
  coverage, zero for future timestamps and null without evidence.
- Include the latest request by entry ID, across revisions. Count latest
  waiting, active (admitted or running), failed, blocked and retry states.
  Retain the first retryable interruption reason through readmission,
  alongside the current status and reason. Use checked attempt history.
- Price current groups lacking verification and queued refreshes or
  retries of the current revision once each, excluding active work on
  that revision. Use the checked group for three primary lengths plus
  one per sidecar. Sum listing `logical_bytes` (null when excluded) into
  `pending_bytes`, using decimal strings above u64. Measured hash, tool
  and network bytes remain null. Logical costs cannot predict SMB traffic.
- Match `--path` as a literal case-sensitive substring and `--state` as
  one evidence or exclusion state or latest request status. Stop at the
  requested number of matches plus the CLI lookahead. Continue from the
  last returned ID. Expect exact continuation on an unchanged catalog.
  Preserve the flat listing fields and expose the additional details.
- Document setup and interpretation. Exercise the generated 5,463 movies
  and compare coverage and paginated pending IDs and costs independently.
  Reports must leave the queue and media untouched.

## Failure model

- Actors and deployments — local CLI operators and automation using a
  SQLite catalog, including concurrent publication by the control plane.
- Invariants and assets at stake — existing evidence, current membership,
  correct request and cost attribution, deterministic pages and read-only
  reporting. Contradictory records encountered by checked readers stop
  the report with a database error, including before state classification.
- Accepted failure classes — later pages can reflect newer commits because
  the CLI holds no snapshot between invocations. Coverage scans the root
  and proof caches grow with its history. Listing stops decoding after
  lookahead and makes no assertion about unvisited rows.
- Covered elsewhere — membership and publication rules under ADR 0193,
  recovery under ADR 0192, budgets and scheduling in #1463, SMB in #1330.

## Threat model

- Added boundaries — CLI state and path supplied by operators. Restrict
  state to the vocabulary, bind literal text and retain page bounds.
  Invalid CLI input gets the existing bad-argument envelope.
- Widened boundaries — SQLite records to CLI output. Operators already
  have catalog access. Treat persisted data as untrusted. Use checked
  group and request readers, typed IDs, checked arithmetic and JSON
  serialization. Errors use existing envelopes without a partial report.
- Out of scope — network callers and filesystem access. This change
  introduces neither remote endpoints nor media operations.
