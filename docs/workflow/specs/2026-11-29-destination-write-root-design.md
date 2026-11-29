# Byte-work declarations name the destination root (#484) — design

Decision record: [ADR 0147](../../adr/0147-declared-write-root-is-the-resolved-destination.md).

## Problem

`declaration_for` gives the seven output-producing operations a `write` entry on the root that
they read. They actually write into the staging root (`remux`, `transcode_video`,
`transcode_audio`, `extract_audio`, `edit_tracks`, `commit_artifact`) or into the backup root
(`back_up_file`). When these differ from the source, the declaration points to the wrong root
twice: it claims a root the ticket never writes, and it omits the root the ticket does write.
#476 owner admission would then admit the work on the wrong node.

## Design

1. `access_declaration.rs` owns `destination_role(OperationKind) -> Option<DestinationRole>`.
   It maps `back_up_file` to Backup, the other six operations to Staging, and every other
   operation to `None`.
   `declaration_for(operation, source, destination: Option<StorageRootId>)` returns a
   `Config` error when `destination.is_some() != destination_role(operation).is_some()`.
   For an output-producing operation, it builds:
   - with a location source: `[StorageRoot(dest): write, FileLocation(src, loc): read]`;
   - with a root source where `dest == src`: `[StorageRoot(src): read, write]`, which is
     unchanged;
   - with a root source where `dest != src`: `StorageRoot(src): read` and
     `StorageRoot(dest): write`, sorted ascending.
2. `access_declaration::declare(operation, source, destination, rendered_payload)` is the
   one rendering entry point. It writes `destination_storage_root_id` into the payload object
   when `destination` is `Some`, then returns `declaration_for(...)`. Both renderers and
   `WorkflowTicketPayload::new_for_test` call it, so the key and the entry come from the same
   value. `scan/run.rs` passes `None`.
3. `envelope::ticket_destination(cp, operation, root)` resolves
   `destination_root(role, root)`, or returns `None` when the operation has no role.
   `policy_envelope` and `expansion_envelope` take the resolved `Option<StorageRootId>`, and
   no longer call `staging_destination` or `destination_root`. `backup_child_envelope`
   resolves Backup from the staged-output root once and returns that value with the envelope.
4. Root render (`executor/tickets.rs::render_node_ticket`) resolves the destination once from
   the branch source root. Expansion (`spec_for_branch`) does the same, unless the caller
   passes a child envelope. In that case, the envelope's resolved destination is used: the
   backup child gets its backup root, and the verify child gets `None`.
5. `validate_artifact_access` reads `destination_storage_root_id`. A present value must be a
   non-zero integer; anything else is rejected. On a non-byte-touching operation, the key must
   be absent. On a byte-touching operation, the value is passed to `declaration_for`, whose
   role check rejects a missing destination on the seven operations and a present one on the
   other five. When `media_dispatch` names an `output` or `destination` root, as read by
   `envelope::parent_envelope_output`, that root must equal the key. This binds the key to the
   envelope at decode time. This serves completion criterion 1: the declaration and the
   resolver cannot drift.

## Failure model

1. **Actors and deployments.** These are the workflow executor and expansion paths in one
   control plane, plus the ADR 0070 lease acquisition in that process. The design targets a
   single-node or multi-node owner deployment under ADR 0050.
2. **Invariants and assets at stake.** The persisted ticket payload is a wire contract. A
   declared root must be one the ticket actually touches. The declaration, the payload key,
   and the envelope destination must agree.
3. **Accepted failure classes.**
   - In-flight rows of the seven operations become undecodable after upgrade. This is accepted
     because there is no backfill source; the release drain covers it.
   - Demo `edit_tracks` and `commit_artifact` renders fail without a staging default. This is
     accepted because the same requirement already applies to the envelope children of the
     same transform.
   - The transform children's read entry still names the source root. It is unchanged and
     reported as a follow-up.
   - The destination is recorded at render time. `commit_artifact` resolves staging again at
     prepare, so changing a staging default mid-run can leave a stale declaration. This is
     accepted: it requires an operator to reconfigure the system while tickets are in flight,
     and the drain guidance covers configuration changes.
   - Before the drain completes, the readers of an undrained row behave differently. The
     executor aborts the run. Remote acquisition fails on node-local-dispatch kinds. The owner
     gate admits `edit_tracks` and `commit_artifact` without checking them, because it treats
     a decode failure as no declaration. This is accepted because the drain is mandatory.
     The pass-through is reported as a follow-up.
4. **Covered elsewhere.**
   - Per-ticket failure of undecodable tickets is owned by #486.
   - The drain-set guardrail is owned by #512.
   - Resolver fallback rules were settled by #625 / ADR 0097.
   - A configuration where staging or backup has a different owner surfaces as `MixedOwner` at
     acquisition under ADR 0070. That outcome is intended.

## Success

- S1: The write entry equals `destination_root(destination_role(op), root)` for the seven
  operations, on both render paths. A test asserts that it agrees with the resolver and with
  the envelope destination.
- S2: The read entry still names the source location.
- S3: A two-root test (staging default pointing to a second root) declares read on the source
  and write on the second root, for a root-rendered ticket and for an expansion-rendered
  ticket.
- S4: Decode fails for a payload of the seven operations that has no key, a zero key, a key
  that differs from the declaration, or a key that differs from the envelope's root. Decode
  also fails when one of the other eight operations carries the key.
- S5: ADR 0069 and ADR 0070 gain `Later decision` back-references. The
  `docs/release-process.md` #484 paragraph states that the drain is mandatory until #486
  lands. The 475 spec paragraph near line 488 is corrected.

## Validation

| Contract | Mode | Evidence |
|---|---|---|
| S1, S2, S3 mapping | focused-test | `access_declaration_test.rs`: two-root location/root cases, collapse case, role mismatch errors |
| S4 gate | focused-test | `ticket_payload_test.rs`: missing / zero / mismatched / misplaced key rejected; two-root accepted |
| S1, S3 root render | focused-test | new `executor/tickets_test.rs`: root `back_up_file` ticket with backup default → second root; write = payload key = envelope destination |
| S1, S3 expansion | focused-test | `expansion_test.rs`: remux child with staging→second root; write = envelope output root |
| S5 docs | task-test-not-applicable | ADR, spec, and release prose have no executable consumer; the ADR index gate covers the new row |
