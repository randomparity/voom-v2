# Check latest inventory sources before completion (#1376)

Batch acceptance validates only incoming paths. Completion may run later
and also change omitted entries. Check their latest sources while holding
the existing write lock, before count and unread-path classification.

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, the caller’s transaction, schema, protocol 19 and byte ownership.

## Success

- After checking completion authority and the active ledger, validate
  every indexed entry for the root in pages of 256 by ID. Include empty
  locators and dangling references. Count current references against
  accepted observations. A current entry cannot already be missing.
- Decode latest observations, entry state, timestamps and source sessions.
  Validate root, epoch, owner binding, scope, latest locator reference,
  direct batch metadata and accepted positions. A positive sighting
  survives interruption. Group positions by batch within each page.
- Validate start watermarks for active inventory, even with no entries,
  and for each distinct latest source. A watermark must name
  a rooted location. A retirement attributed to an earlier scan proves
  it could not have been live. Preserve same-walk and later retirements
  consistent with the source. Use session order even when clocks tie.
  Check the source's attributed retirement count and upper bound, including
  the case of a missing watermark. A walk cannot both observe the watermark
  locator as a primary and retire it as absent.
- Compare these starts in session order across pages of 256. Root epochs
  cannot decrease. A mark still live today constrains every later start.
  A scan retirement ends this constraint after the retiring scan starts.
  Without attribution, apply the bound through its last recorded start.
  Reject a missing or smaller maximum while any earlier bound applies.
  Retiring a larger maximum can expose an older, smaller bound again.
- Corruption returns a database error before a request count conflict
  or any completion mutation. After a caller commits a rejection, entry
  references, flags, holds and running status remain as before the call.
  A count error alone stays a conflict. Leave full and selected completion
  and batch acceptance unchanged.

## Failure model

- The control plane serializes sessions per root. A caller prepares and
  completes in one transaction. Acceptance can precede it by many commits.
- A coherent rewrite without independent contradiction is undetectable.
  Without scan attribution a retired location does not prove which scan
  preceded it. Repeated direct starts with that same location still
  establish its presence at intervening starts. After the last such
  start, the reader cannot reconstruct the retirement order.
- Older full scans could retire a locator listed only as a sidecar.
  Only a primary observation disproves retirement across writer versions.
- This validates the latest indexed sources. It cannot establish whether
  an inherited timestamp survived a change or omission. #1402 owns that
  history, direct publication and intermediate retirement epochs. #1395
  owns holds and #1391 owns grouped publication. No new producer.

## Threat model

Stored SQLite rows are untrusted. Decode values before classification.
Use fixed SQL and bound values. Read all root entries once, with indexed
lookups and grouped batch checks. Seek forward from the earliest latest
source to the active session, probing the observation index for this
root’s sessions. The write lock covers this session range. Keep the last
referencing session ID for each distinct mark. The comparison retains
overlapping bounds with distinct expiry scans and one live maximum. No media reads,
permissions or public entry points change.
