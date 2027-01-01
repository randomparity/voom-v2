# Verification history for movie inventory (#1465)

## Problem

A verification can outlive its group. The latest listing alone cannot
show that an older scan published it or that losing both verification
fields was possible. A request can queue while admission is busy.

## Decision and scope

Extend the store's shared inventory entry reader under the caller's
transaction ([ADR 0193](../../adr/0193-inventory-drains.md)). A check
at admission would miss the queue. Replaying completion on every entry
would repeatedly walk the catalog. Use indexed evidence for this locator
and share expensive historical lookups within a page. Keep the present
membership checks from #1338, including the started sighting and batch.

1. Find the last full or selected observation at or before the sighting
   on this root. Check the timestamp and publisher as a pair. For a
   present entry, check the direct batch, accepted instant, evidence,
   owner, ticket and original assignment even if verification cleared.
   Validate named objects, locator and size before comparing sidecars.
   For selected scans use the revision eligible at admission. A newer
   inventory attempt, intervening full sighting or retirement at this
   path displaces the pin. Intervening full walks must share the pinned
   epoch. Later walks cannot invalidate a past admission.
2. Follow inventory and full walks through the last sighting in ID
   order, 32 at a time. Preserve epoch order across pages and after
   clearance, including sources without proof. Compare discovery, completed groups and direct evidence
   with the existing transition rules. A changed group, epoch, inventory
   omission or attributed retirement breaks inheritance. Check the
   evidence used for the comparison before classifying the result.
3. A successful full walk without a sighting may have left the path
   unread. A readable omission would retire an eligible unprotected
   location and relisting would hold a surviving occupant. For an unmoved
   survivor inside the start watermark, missing or different holds rule
   out that omission. With a matching hold check explicit sidecar and
   viable primary protection. Check retirement against a successful
   full walk, its watermark, timestamp and count. A named sidecar
   cannot be a retirement of that same walk. Nor can a different
   location retire at the address of a witnessed unmoved survivor.
   Share the paged sidecar lookup across both checks.

   A later or moved occupant alone cannot establish where it was
   at a gap. Keep any possible omission pending through the first
   following sighting, including across walk pages. A relist after
   absence takes the then-live location. If an unmoved occupant is
   already witnessed at relist, its hold must agree. A proved absence
   of an indexed entry requires that lookup independently of proof
   clearing. An earlier viable interval still explains cleared proof even if another interval
   cannot. An unread path alone never clears proof. Reuse completion's
   ordering rule for a hold and its primary protection check. This
   adds constant state per locator to the existing forward walk.
4. Distinguish required publication from possible publication. A selected
   sighting publishes. A full batch may leave a protected replacement
   unpublished. Use a surviving pre-start version where conclusive.
   Before the witnessed index boundary a full batch need not have
   populated inventory. Allow pre-index completion-only evidence and
   verification without a request where those records predate tracking.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, one active session per root, caller-owned transactions,
durable ticket scheduling, control-plane publication, owner-only reads,
full-scan authority and existing CLI envelopes. No schema change.

## Success

The #1465 cases above apply to listing and selection before current
availability is classified. Contradictions return a database error and
leave request and event counts unchanged with a sibling active. Exercise
valid controls, legacy upgrades including the latest eligible publisher,
and the generated membership fixture. Document the new failure in the
operator runbook. Reports and scheduling remain with #1464 and #1463.

## Failure model

- Actors and deployments
  - Local CLI operators and control-plane callers using SQLite, including
    upgraded catalogs and selection during another session.
- Invariants and assets
  - Correct proof attribution, continuity, typed bindings and queue atomicity.
- Accepted failure classes
  - Indistinguishable histories remain possible because unread lists and
    exact pre-index publication boundaries were not stored.
- Covered elsewhere
  - Current checks and writers #1338, membership #1328, request recovery
    #1337, #1458 and #1459, experiments #1330.

## Threat model

- New boundaries. None. Widened boundary. More persisted evidence enters
  the shared listing and selection reader.
- Actors. Trust the transaction owner. Treat stored observations, links
  and scan records from earlier runs as untrusted.
- Controls. Bind input values, compose SQL only from fixed projections,
  page history and check IDs, shapes and links. Return database errors
  without echoing evidence or writing queue state.
- Outside scope. Authenticating a consistently fabricated database needs
  an independent authority. This reader checks contradictions in stored facts.
