# Named sidecars and ordered inventory omissions (#1416)

A full walk can skip an unread path. It can also leave a named
sidecar alive while marking the path missing. The first case preserves
the prior entry. The second can acquire a hold. The reader needs to
distinguish them before completing inventory. See
[ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Success

Check gaps already visited by the completion reader. Validate sighting
order before forming an open range. A successful inventory or attributed
retirement at the address sets the latest possible first omission.
Reject reversed omission bounds as database corruption before expanding
any interval. Failed, interrupted and selected walks cannot omit entries.

For explicit protection require a matching sidecar locator in the same
successful full walk. Decode each matching observation once, paging by
its batch and ordinal. Reject a walk that retired its own named
sidecar. End the full-walk search at the first definite absence,
including that walk. A latest active entry with no definite absence
needs no search.

### Matched evidence

The unit of validation is the stored evidence JSON selected by a
matching sidecar, including siblings without an inventory entry.
Use the existing typed decoder and its count and encoded-size limits.
It rejects unknown fields on typed objects, malformed digests and
unknown sidecar roles. Map those errors to database errors.

- Check the primary content hash and optional hash source through the
  decoder. Parse the modification timestamp and check the primary
  size against SQLite's signed range, as direct discovery does.
  Evidence can describe a replacement with different discovery facts.
- For each sidecar check the role and digest through the decoder.
  Require a provider-relative locator and a size in SQLite's signed
  range. Check the decoded membership before recording protection.
- Decode the optional file key as unsigned device, inode and link
  count and require the probe snapshot as a JSON value. A protected
  primary can skip publication before writing inode facts or a media
  snapshot. Only those writers convert the key to signed columns
  and interpret the snapshot. Evidence cannot authorize publication.

Keep the existing batch acceptance rules. A relisted primary uses
its direct proof before the batch replaces the reference. Only the
historical check during completion adds the member syntax and range
checks above.

A surviving pre-start occupant rules out a readable omission without
protection. Evidence can come from an unmoved live location, an attributed
retirement or a later start that names the unmoved occupant. Above the
start mark a later delivery can survive. A missing held ID must itself
have survived at an eligible lookup, even after a subsequent move.
Retirement and lookup share one writer. A replacement cannot arrive
between them. Preserve valid empty holds.

Leave a possible indirect explanation open when the catalog has a
bundle. Historical roles can change. This interim check can admit an
unrelated empty bundle. #1424 owns that case and checks availability
of a distinct primary. Keep #1409’s assignment and #1402’s fixed index
boundary unchanged. #1422 owns joint assignment to eligible statements
and #1423 owns conditional indexing and carried history.

## Validation

Use generated histories with matching and unrelated sidecars, unread
paths, moved holds, empty holds, replacements and damaged evidence.
Check both requested counts and preserved state after caller commit.
Corrupt a superseded observation with one matching member and a
damaged sibling. Check malformed primary fields, typed evidence
errors and size boundaries. Verify a separate batch can relist a
primary without consulting historical member ranges or path syntax.
Measure returned payloads across pages, visits after a deadline and
the retiring walk at that deadline. Retain SQLite scaling tests.

## Failure model

- **Actors and deployments** — The control plane completing inventory
  on local SQLite, including upgraded catalogs.
- **Invariants and assets** — Source and omission order, location
  survival, durable holds, eligibility and atomic completion.
- **Accepted failures** — Unread paths and historical bundle roles are
  not recorded. A catalog with bundles can still allow a false indirect
  explanation pending #1424.
- **Covered elsewhere** — #1424, #1422, #1423, #1391 for grouped
  publication, #1354 for authenticated delivery and #1330 for SMB trials.
  Scan publication owns inode persistence and snapshot interpretation.

## Threat model

Read evidence in the caller’s transaction. Treat persisted data as
untrusted, bind parameters, check numeric conversions and validate
matching evidence before use. Reject corruption before count conflicts
and writes. A coherent rewrite without a surviving witness cannot be
detected. No new channel, byte access or publication authority.
