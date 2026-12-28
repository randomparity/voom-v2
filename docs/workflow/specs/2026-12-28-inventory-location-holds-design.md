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
