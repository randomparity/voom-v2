# Check inherited inventory verification (#1402)

An unchanged listing can carry verification from an older observation.
Check that history during inventory preparation, after ledger validation
and before request counts or writes. Keep the store as the sole reader
under [ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Success

- Find the earliest proven indexed session and batch on this root.
  Inventory and selected sessions date the index from batch zero.
  A surviving reference or retained verification can date it to a
  particular full batch, including one in an interrupted scan.
  Check positions before allowing older full history to stop the search.
- Follow each listing backwards by locator and session ID through unchanged
  indexed observations. Compare epoch, provider identity, size and exact
  modification instant. A retained time needs direct selected or full
  publication at that instant of acceptance, with evidence matching discovery.
  A change breaks continuity even if later reversed.
- Detect lost proof where publication and continuity are certain. Selected
  verification publishes. For a full scan an unmoved live location present
  at scan start establishes whether its bytes matched the evidence.
  A different protected version can stay live without publication.
- A completed inventory omitting the path or an attributed full retirement
  breaks continuity. A missing flag needs a possible omission since the
  latest sighting. Order source and intervening walk epochs by session ID,
  including retirement after an unread walk. Reuse the latest-source
  checks for batch positions and start watermarks across historical proof.
- A contradiction is a database error even with wrong counts. Committing
  the rejection leaves inventory references, flags, holds and running
  session intact. Preserve acceptance and full and selected completion.

## Failure model

- Actors and deployments include the control plane preparing SQLite scans,
  where sessions serialize per root and accepted batches can outlive interruption.
- Assets include the original verification time and prior inventory state.
- Accepted uncertainty includes an older full batch without evidence of
  indexing, unread full paths without a retirement, and a later delivery
  or move without evidence of earlier bytes. Those facts alone cannot
  prove a lost timestamp or contradict publication. A coherent rewrite
  leaving no independent evidence is undetectable.
- Latest sources belong to #1376, holds to #1395 and groups to #1391.

## Threat model

No new entry points. The widened SQLite read treats persisted facts as
untrusted, including observations from authenticated workers. Use fixed
queries with bound parameters, typed decoders and contextual database
errors. Page entries, predecessors and scan starts. Keep distinct batch
positions and relevant starts across pages. Work under the write lock
grows with retained history. No media reads or new authorization decisions.
