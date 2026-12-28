# Validate acquisition of inventory location holds (#1395)

Policy excludes a location by ID. During inventory completion check
whether the latest inventory listing could have acquired that ID.
An address can change hands after acquisition. Comparing with today’s
occupant alone would reject genuine moves. Extend the paged completion
reader with held address and version data and use the immediate predecessor
already read for verification. This avoids replaying history per path.

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Success

- For an active entry whose latest source is an inventory, decode the held
  location by ID. A different address requires a move. Retirement needs
  its own epoch increment. An unmoved live occupant cannot have been
  displaced by a higher ID. A lower held ID could have moved away before
  the occupant arrived. These address checks hold even after an empty start.
- With no prior listing, an equal-size version cannot be held. A conflicting
  size at the address by scan start must be held. A higher ID than the
  watermark could have arrived during or after acceptance.
- Changed size, timestamp, identity or root epoch requires a fresh lookup
  even when the live version has the listed size. An unpublished full
  predecessor cannot pass on verification to a matching inventory.
  When the latest inventory has no verification after a direct predecessor,
  check a fresh lookup and retain existing lost-verification checks.
- For a full batch before proven indexing allow either a first listing
  or a feasible acquisition after indexing. Only a batch marked processed
  at acceptance could have populated the index. For example, full size 1
  followed by inventory size 2 requires holding an unmoved size 1 occupant
  present at inventory start in both histories.
- A held address needs a real destination root and a rooted locator
  without legacy fields. Missing joined versions cannot supply zero sizes.
- Before #1402’s independently proven index boundary, require a single
  transition to indexing for immediate acquisitions on this root.
  Each full batch was projected as a whole or left unindexed. A first
  listing rules out indexing its predecessor if a fresh lookup could
  not produce the hold or the predecessor lacks the acceptance marker.
  A hold impossible on first listing requires the indexed alternative,
  which must still pass the existing source and publication checks.
- Evaluate those indexed checks once per immediate predecessor, even
  when a first listing could explain the hold. Do not confuse missing
  support for verification with failure to decode a source. Run the
  same acceptance, comparison and direct publication checks as for a
  required indexed predecessor. If only the indexed alternative fails,
  require the predecessor to be unindexed. If neither survives, reject.
  Keep shared row, batch, acquisition and delivery errors unconditional.
- A batch forced into the index by another hold must pass the same
  checks regardless of page order. Include forced starts in the existing
  watermark validation. Discard optional starts strictly before the
  latest feasible transition. Preserve genuine pre-index sightings.
- Fresh holds are unique within an accepting inventory batch across
  pages. An inherited hold or a separate acceptance can reuse an ID.
- Order predecessors by (session ID, batch sequence). Keep the latest
  position required to be unindexed and the earliest position required
  to be indexed across every page. Reject if the former reaches or
  passes the latter. When both explanations work neither bound moves.
  These constraints never replace the independently proven boundary.
- Resolve delivery evidence in inventory batch order before settling
  the bounds. A held ID proves all lower unmoved live IDs on the same
  root were present by that acceptance, even after an empty start.
  Include earlier holds and starts, never borrow a later hold for a
  prior acceptance. Preserve a genuine later higher delivery.
  Group the existing evidence by acceptance, keeping typed IDs and
  batch positions for pending comparisons. No extra database reads.
- Reject proven contradictions as database errors before count conflicts
  or mutations. A caller commit leaves prior references and session state
  unchanged. Preserve #1402’s verification checks and existing history bounds.

## Failure model

- The control plane prepares inventory in SQLite under the existing
  transaction. Policy eligibility depends on stored location IDs.
- Treat SQLite rows as untrusted. Check numeric ranges and structure,
  use bound values and page evidence. No new input or media access.
- Delivery within a walk, unrecorded former addresses and pre-index
  observations may leave several plausible histories. Preserve any viable
  outcome. A coherent rewrite without independent evidence is undetectable.
- #1407 owns inherited holds, omissions, movement and retirement ordering.
  This check never orders sessions on different roots. #1391 owns grouped
  publication. No policy reader or writer changes.
