# Set-based queries for policy input sets, tool preflight and continued phases (#1037)

## Problem and authority

Three control-plane planning paths issued per-item queries: policy input-set building
(`create_policy_input_set_from_whole_scan` / `_from_root`: locations plus every historical
snapshot per live version), tool preflight (`resolve_target_owner` per target), and
`continued_dispositions` (ids per file and node, then `get` per ticket). Frozen authority:
issue #1037 WORK:SCOPE token `q1037-459d6d15`. Excluded: the whole-scan in-transaction root
check (`file_version_has_available_root_in_tx`), the VAAPI 10-bit preflight gap, migrations
and indexes (#1035), `media/identity.rs` (#1021).

## Design

Store (`voom-store`), all `json_each`-bound id sets, no schema change:

- `SqlitePolicyInputRepo::list_live_rooted_locations_for_versions(&[FileVersionId])` returns
  live rooted locations as `(version, location, root)` ordered by location id, the order
  `list_live_file_locations_by_version` yields per version.
- `SqlitePolicyInputRepo::latest_media_snapshots_for_versions(&[FileVersionId])` returns the
  highest-id snapshot per version (what `.next_back()` of the ascending list selected).
- `resolve_file_locations(executor, &[(location, declared root)])` returns one
  `Result<ResolvedLocation, AccessResolutionError>` per request, in request order; it shares
  `resolved_location_from_row` with `resolve_file_location`, so classification cannot drift.
- `SqliteTicketRepo::ticket_refs_for_workflow_phase(scope)` (id, node id, source version per
  ticket of a phase, id order) and `ticket_states(&[TicketId])`. The per-node
  `ticket_ids_for_workflow_phase_scope` and its two `ControlPlane` wrappers lose their last
  production caller and are removed.

Control plane:

- Input sets: list live versions (existing query), read all their live rooted locations once,
  decide eligibility per version in version order (whole-scan: first available root, lazily
  resolving each distinct root once as today; root-scoped: any location in the root), read
  latest snapshots for the eligible versions once, then build members in version order with
  ordinals `1..n`. Skips are counted exactly as before.
- Tool preflight: one location read for all targets, `single_live_rooted` (now shared with
  `operation_source`) classifies zero/several rooted locations as the same `Unavailable`
  observation, one batched `resolve_file_locations`, then owners are assembled in target
  order. `InvalidRootState` / `InvalidLocationState` stay `Unavailable`; every other
  resolution error stays a database error.
- `continued_dispositions`: one phase ticket-ref read, grouped by `(node id, source version)`,
  one state read for the tickets of planned nodes. Disposition order, state order per file
  (node order, then ticket id) and the error classes are unchanged: a ticket listed but absent
  from the state read is `NotFound`; empty/non-terminal states stay `Internal`.

## Failure model

- A database failure in any batched read aborts the call with the repository's error, as the
  first per-item failure did. Errors that depended on per-item evaluation order keep their
  order because eligibility and owner assembly still run per item in input order over
  prefetched rows (for example the whole-scan "missing storage root" database error is only
  raised for a root reached before an available one).
- Corrupt rows: a rooted location without root or locator is a database error; ids are
  checked-converted.
- Reads are not one snapshot: a location retired between the batched reads behaves like the
  per-item reads already did between their queries; the transactions that consume the result
  are unchanged.
- Transaction boundaries and ADR 0086 openers are untouched (all new calls are pool reads).

## Success

- Existing behavior pins plus new ones: member order and latest-snapshot choice for both
  builders, unavailable-target order in preflight, per-file disposition resolution, and
  rejection of missing/non-terminal tickets.
- Statement-count tests (test-only pool with sqlx statement events, serialised by a gate)
  show the planning reads cost 2 statements for 2 and for 20 versions, owner resolution 2 for
  2 and 8 targets, and continued dispositions 2 for 2 and 12 files.

## Plan

1. Store queries and tests. 2. Rewrite the three call sites. 3. Pin and count tests.
4. `just ci`.
