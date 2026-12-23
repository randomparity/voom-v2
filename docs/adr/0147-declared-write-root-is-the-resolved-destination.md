# ADR 0147 — A byte-work declaration's write names the resolved destination root

## Status

Accepted

## Context

ADR 0069 maps the seven output-producing operations (`remux`, `transcode_video`,
`transcode_audio`, `extract_audio`, `edit_tracks`, `back_up_file`, `commit_artifact`) to a
`write` entry on the root the ticket *reads*. The bytes land elsewhere: media envelopes stage
output under `destination_root(Staging, source)` (`workflow/plan/envelope.rs`), a backup lands
under `destination_root(Backup, …)`, and `commit_artifact` resolves its pre-promotion address
inside the staging root (`resolve_pre_promotion_target`, ADR 0097). ADR 0070's owner
resolution (#476) therefore had to be told not to read the write entry as a destination.

`validate_artifact_access` re-derives the expected declaration from `rendered_payload` without
a database read, on both encode and decode. Any destination it checks must therefore be carried
in the payload. Issue #484 records the original framing (an output-root rule); ADR 0097 removed
that rule's fallback and confirmed that pre-promotion writes are contained by the staging root,
not the output root.

## Decision

- Each output-producing operation has one **destination role**, owned by
  `access_declaration::destination_role`: `back_up_file` → backup; the other six → staging.
  Promotion onto the output root is the control plane's promotion step, not one of these
  tickets, so no ticket declares the output role.
- A renderer resolves the destination **once per ticket** with `destination_root(role, root)`,
  where `root` is the root whose bytes the ticket reads (the staged-output root for a
  transform's backup child, the source root otherwise). It writes the id into
  `rendered_payload.destination_storage_root_id`, and the media envelope consumes the same value
  instead of resolving again. Root render (`executor/tickets.rs`) and expansion
  (`plan/expansion.rs`) follow the same rule.
- The declaration's `write` entry targets that root; the `read` entry is unchanged. When the
  destination equals the source root and the source is root-addressed, the entries collapse to
  today's single `[read, write]` entry.
- `validate_artifact_access` requires `destination_storage_root_id` (non-zero) exactly for the
  seven operations, rejects it on every other operation, and compares the declaration against
  `declaration_for(operation, source, destination)`. When the payload's `media_dispatch`
  envelope names an output or destination root, that root must equal the key.

## Consequences

- #476 / ADR 0070 may read the write entry as the destination root, and an owner check now
  refuses a ticket whose staging or backup root is owned by a different node (`MixedOwner`).
- Wire break: every persisted ticket of the seven operations lacks the new key and becomes
  undecodable. There is no backfill, because the old row never recorded the destination. The
  deployment quiesces and drains per `docs/release-process.md`. Until #486 lands, the drain is
  mandatory, because the readers of an undrained row react in three ways:
  - The executor aborts the ticket's workflow run.
  - Remote acquisition fails every acquire that sees an undrained node-local-dispatch ticket.
    `legacy_workflow_media_ticket` maps the decode error to a database error.
  - The acquisition owner gate admits an undrained `edit_tracks` or `commit_artifact` ticket
    without a gate check. `resolve_ticket_owner_locality_in_tx` treats a decode failure as "no
    declaration".
- The declaration records the destination at render time. `commit_artifact` resolves staging
  again at prepare, so changing a staging default while such a ticket is in flight can make
  the declared root and the root actually written differ.
- Rendering the demo `edit_tracks` and `commit_artifact` children now requires a configured
  staging default. Before this change, only envelope operations required it.
- The read entry of a transform's children still names the source root, not the staged-output
  root they actually read; that is unchanged here.

## Considered & rejected

- **Derive the write root from `media_dispatch.destination` inside the gate.** verified:
  `rg -n is_node_local_media_dispatch -A18 crates/voom-core/src/taxonomy/operation_kind.rs`
  at `0182ec65` lists no envelope for `edit_tracks` or `commit_artifact`, so two of the seven
  operations would still need a second carrier.
- **Resolve the destination inside `validate_artifact_access`.** judgment: it would make the
  DB-free gate async and DB-bound on every decode, and the decode would answer with
  current configuration rather than what the ticket was rendered against.
- **Declare the output root (the issue's original criterion).** verified: `rg -n
  "resolve_output_target\(" crates/voom-control-plane/src` at `0182ec65` finds only one
  non-test caller, `workflow/coordinator/promotion.rs:777`, so output is written only by
  promotion. The envelopes stage through `staging_destination` (`envelope.rs`), and commit
  stages through `resolve_pre_promotion_target` (`artifact/commit/prepare.rs:235`).
  `edit_tracks` has no production writer; the staging role for it is a judgment that it
  follows the other pre-promotion mutations.
- **Name the output with a `planned_artifact` entry.** judgment: no artifact handle exists at
  render time (ADR 0069, D3).
- **Do nothing and keep ADR 0070's caveat.** judgment: owner admission would then still pass
  a ticket whose write lands on a root that its node does not own, which ADR 0050 forbids.
- **Version the declaration so that old rows stay decodable.** verified: ADR 0069 and issue
  #475 criterion 6 forbid a second accepted wire format; this was excluded with the operator's
  approval.
