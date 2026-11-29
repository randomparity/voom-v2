# Destination write root (#484) — implementation plan

Goal: the declared `write` entry of the seven output-producing operations names the root the
ticket writes, carried in `rendered_payload.destination_storage_root_id` and checked DB-free.

Architecture: `access_declaration.rs` owns the operation→destination-role table and the single
`declare` entry point that stamps the payload key and builds the declaration from one value.
`envelope.rs` resolves the role to a root once per ticket and its envelope renderers consume
that value. `ticket_payload.rs` validates key and declaration together. Spec:
`docs/workflow/specs/2026-11-29-destination-write-root-design.md`; ADR 0147.

Tech stack: Rust 2024, tokio, sqlx/SQLite, serde_json.

Expected implementation size: 250–360 changed lines (M) — two code tasks (one commit) over
six source files, their sibling tests, about five fixture call sites, and four prose edits.

## Global Constraints

- Unit tests live in sibling `<source>_test.rs` files (`just check-test-layout`).
- Never pair tokio paused time with a real `SqlitePool`; tests use the pinned `.test-tmp`.
- Clippy pedantic, no `unwrap`/`expect`/`panic` in production code (`just lint`).
- Do not edit `executor/mod.rs` or `executor/expansion.rs` (owned by sibling workers). In
  `executor/mod_test.rs` the orchestrator approved exactly two call-site edits: the third
  `declaration_for` argument (`None`) at ~3058 (`HashFile`), and
  `rendered_payload["destination_storage_root_id"] = json!(3_u64)` plus
  `declaration_for(operation, Some(&source), Some(StorageRootId(3)))` at ~3880-3886
  (`TranscodeVideo`). Nothing else in that file changes.
  `WorkflowTicketPayload::new_for_test` keeps its signature.
- No SQL migration. No declaration schema version (excluded, ADR 0069).
- Iteration: `cargo test -p voom-control-plane <filter>`, `just fmt-check`, `just lint`,
  `just source-checks`; final: one `just ci`.

## File map

| File | Now owns | Will own |
|---|---|---|
| `workflow/plan/access_declaration.rs` | op→rights | + `destination_role`, `declare`, destination-aware `declaration_for` |
| `workflow/plan/ticket_payload.rs` | gate | gate reads `destination_storage_root_id`; `new_for_test` stamps it via `declare` |
| `workflow/plan/envelope.rs` | envelopes + `destination_root` | + `ticket_destination`; renderers take the resolved destination |
| `workflow/plan/expansion.rs` | child render | resolves once per child; backup child uses envelope's destination |
| `workflow/execution/executor/tickets.rs` | root render | resolves once; passes to envelope and `declare` |
| `scan/run.rs` | scan ticket | call site passes `None` |

No obsolete path remains: `staging_destination` loses its envelope callers and is deleted if
unused; `destination_root` stays (used by `operation_source.rs`).

## Task 1 — declaration and gate

Files: `access_declaration.rs`, `access_declaration_test.rs`, `ticket_payload.rs`,
`ticket_payload_test.rs`, `scan/run.rs`, `expansion_test.rs` (helper call sites).

Interfaces produced:

```rust
pub(crate) const DESTINATION_KEY: &str = "destination_storage_root_id";
pub(crate) const fn destination_role(op: OperationKind) -> Option<media_dispatch::DestinationRole>;
pub(crate) fn declaration_for(op: OperationKind, source: Option<&TicketStorageSource>,
    destination: Option<StorageRootId>) -> Result<Option<ArtifactAccessDeclaration>, VoomError>;
pub(crate) fn declare(op: OperationKind, source: Option<&TicketStorageSource>,
    destination: Option<StorageRootId>, rendered_payload: &mut Value)
    -> Result<Option<ArtifactAccessDeclaration>, VoomError>;
impl TicketStorageSource { pub(crate) const fn storage_root_id(self) -> StorageRootId; }
```

Verification:

- Contract "write names destination, read names source". Mode: focused-test.
  `access_declaration_test.rs::output_write_names_the_destination_root` (location source,
  dest 9 ≠ src 3 → `[StorageRoot(9): write, FileLocation(3,7): read]`) and
  `root_source_with_distinct_destination_declares_two_roots`. Red: no 3-arg
  `declaration_for` (compile error). Green: `cargo test -p voom-control-plane access_declaration`.
- Contract "role/destination agreement". Mode: focused-test.
  `destination_presence_must_match_the_role` — `Remux` with `None` and `ProbeFile` with
  `Some` both `Err`. Same command.
- Contract "gate binds the key". Mode: focused-test. `ticket_payload_test.rs`:
  `decode_rejects_output_payload_without_destination`, `…_zero_destination`,
  `…_destination_on_non_output_operation`, `…_declaration_naming_another_destination`,
  `decode_accepts_two_root_declaration`. Red: a pre-#484 payload decodes. Green:
  `cargo test -p voom-control-plane ticket_payload`.

Steps:

1. Write the tests above; run; observe compile failure.
2. In `access_declaration.rs` add `destination_role`: `BackUpFile → Some(Backup)`; `Remux |
   TranscodeVideo | TranscodeAudio | ExtractAudio | EditTracks | CommitArtifact →
   Some(Staging)`; else `None`. Make `storage_root_id` `pub(crate)`.
3. Change `declaration_for` to take `destination`. Before the byte-touching early return:

   ```rust
   if destination.is_some() != destination_role(operation).is_some() {
       return Err(VoomError::Config(format!(
           "operation {} destination presence does not match its destination role",
           operation.as_str())));
   }
   ```

   In `entries_for(operation, source, destination)` the output arm becomes:

   ```rust
   let dest = destination?; // role check above guarantees Some
   Some(match location {
       Some(location) => vec![entry(root_target(dest), &[Write]),
                              entry(location_target(root, location), &[Read])],
       None if dest == root => vec![entry(root_target(root), &[Read, Write])],
       None => { let mut e = vec![entry(root_target(root), &[Read]),
                                  entry(root_target(dest), &[Write])];
                 e.sort(); e }
   })
   ```

4. Add `declare`: if `Some(d)`, insert `DESTINATION_KEY: d.0` into the payload object
   (`Config` error if not an object); return `declaration_for(op, source, destination)`.
5. `ticket_payload.rs::validate_artifact_access`: read the key first —
   `None` → `None`; `Some(v)` → `v.as_u64().filter(|id| *id != 0)` else error
   `"rendered_payload.destination_storage_root_id must be a non-zero integer"`. A
   non-byte-touching operation with a present key → error. Pass it to `declaration_for`.
   Then, if `envelope::parent_envelope_output(&self.rendered_payload)` returns
   `Some((root, _))` and `Some(root) != destination`, return the error
   `"rendered_payload.destination_storage_root_id does not match the media_dispatch output root"`.
   Add `decode_rejects_destination_disagreeing_with_envelope` to `ticket_payload_test.rs`.
6. `new_for_test`: destination = existing key or `root` when `destination_role` is `Some`;
   call `declare` instead of `declaration_for`.
7. `scan/run.rs`: add `None` argument. `expansion_test.rs:734,772` (hand-built payloads):
   pass `destination_role(operation).map(|_| source.storage_root_id())` through `declare`.
8. Run the two focused green commands. Do not commit yet: the renderer call sites move in
   Task 2, and the repository keeps every commit building, so Tasks 1 and 2 land as one
   commit.

## Task 2 — single resolution on both render paths

Files: `envelope.rs`, `expansion.rs`, `executor/tickets.rs`, `expansion_test.rs`,
new `executor/tickets_test.rs`.

Interfaces consumed: Task 1's `destination_role`, `declare`, `storage_root_id`. Produced:

```rust
pub(crate) async fn ticket_destination(cp: &ControlPlane, op: OperationKind,
    root: StorageRootId) -> Result<Option<StorageRootId>, VoomError>;
pub(crate) async fn policy_envelope(cp, branch_id, op, source, operation_payload,
    destination: Option<StorageRootId>) -> Result<Option<Value>, VoomError>;
pub(crate) async fn expansion_envelope(cp, op, branch, rendered_payload,
    destination: Option<StorageRootId>) -> Result<Option<Value>, VoomError>;
pub(crate) struct ChildEnvelope { pub media_dispatch: Value, pub destination: Option<StorageRootId> }
// defined in envelope.rs; built by the two child-envelope callers:
pub(crate) async fn backup_child_envelope(cp, branch_id, parent_rendered_payload)
    -> Result<Option<ChildEnvelope>, VoomError>; // destination = Some(backup root resolved once)
// verify_child_envelope keeps its signature; expand_backup_completion wraps its Some(value)
// as ChildEnvelope { media_dispatch: value, destination: None }.
```

Verification:

- Contract "expansion declaration agrees with resolver and envelope on a second root".
  Mode: focused-test. `expansion_test.rs::remux_child_declares_write_on_the_staging_root`:
  seed root 9_000_002 in the test library, set the test root's `default_staging_root_id`
  to it, expand quality→remux; assert declaration
  `[StorageRoot(9_000_002): write, FileLocation(TEST_ROOT, loc): read]`, payload key
  9_000_002, envelope `output.storage_root_id` 9_000_002. Red: write names `TEST_ROOT`.
  Green: `cargo test -p voom-control-plane remux_child_declares_write`.
- Contract "transform backup child uses the envelope's backup root". Mode: focused-test.
  Extend the existing transform→backup test: declaration write root equals envelope
  destination root. Green: `cargo test -p voom-control-plane transform_completion`.
- Contract "root render agrees". Mode: focused-test. New sibling
  `executor/tickets_test.rs` (linked by `#[path]` from `tickets.rs`; `mod_test.rs` is a
  sibling worker's file): `root_backup_ticket_declares_write_on_the_backup_root` builds a
  `WorkflowExecutor::with_options(cp, WorkerRuntimeRegistry::default(),
  WorkflowExecutorOptions::for_tests())`, a one-node plan (`BackUpFile`,
  `policy_target: FileLocation`) over `seed_test_rooted_location`, sets the test root's
  `default_backup_root_id` to a seeded second root 9_000_002, and calls the private
  `render_node_ticket`. It asserts the declaration write root, payload key and envelope
  `destination.storage_root_id` all equal 9_000_002 and the read entry names the source
  location. Red: write names `TEST_ROOT`. Green:
  `cargo test -p voom-control-plane root_backup_ticket_declares_write`.

Steps:

1. Write the expansion tests; observe red.
2. `envelope.rs`: add `ticket_destination` (role → `destination_root(cp, role, root)`);
   give `policy_envelope`/`expansion_envelope` a `destination` parameter and replace each
   `staging_destination(...)` / `destination_root(... Backup ...)` call with
   `required_destination(destination, operation)?` (a `Config` error naming the operation
   when `None`). `audio_envelope` takes it too. `backup_child_envelope` resolves
   `destination_root(Backup, staged_root)` once, renders with it, and maps
   `binding_result(...)`'s `Option<Value>` to `ChildEnvelope { media_dispatch, destination:
   Some(backup_root) }`. `ChildEnvelope` is defined in `envelope.rs` (so both modules see it).
   Delete `staging_destination` if unused.
3. `expansion.rs::spec_for_branch`: replace `child_envelope: Option<&Value>` with
   `child: Option<&ChildEnvelope>` where
   `struct ChildEnvelope { media_dispatch: Value, destination: Option<StorageRootId> }`.
   Destination = `child.map(|c| c.destination)` or else
   `ticket_destination(ctx.control, operation, source.storage_root_id())` when the branch has
   a source. Pass it to `expansion_envelope` and `declare`.
4. `executor/tickets.rs::render_node_ticket`: resolve once from
   `branch.storage_source` root; pass to `policy_envelope` and `declare`.
5. Fixture sweep: `rg -n 'declared_artifact_access|declaration_for\(' crates --glob '*test*'
   --glob 'tests/**'`. Update every hand-built payload of the seven operations so that it
   carries the key, and set the key to the declared write root. Known payloads:
   - `cases/execution/remote_execution/mod_test.rs:3208` (`back_up_file`);
   - `voom-api/tests/remote_execution_route.rs:1235` (`transcode_video`);
   - `expansion_test.rs:734,772`;
   - the two approved `executor/mod_test.rs` call sites (Global Constraints).
   Also seed staging defaults where demo `issue`/`use-lease` children now need them.
6. Run the focused commands, then `cargo test -p voom-control-plane`,
   `cargo test -p voom-api --test remote_execution_route`, `just fmt-check`, and `just lint`.
   Commit Tasks 1 and 2 together as
   `fix(workflow): declare the resolved destination root as the write target`.

## Task 3 — records and release guidance

Files: `docs/adr/0069-*.md`, `docs/adr/0070-*.md` (append `## Later decision: declared
destination root` naming ADR 0147 and #484; it supersedes ADR 0069's write-entry consequence
and ADR 0070 constraint 1 without editing their bodies), `docs/release-process.md` (only the
paragraph beginning "That edit is already scheduled", ~line 185: replace "adds a second
`storage_root` entry" with the moved write entry plus the new `destination_storage_root_id`
key, keep the drain, state it is mandatory until #486 lands, and add one sentence naming the
acquire-path reactions from ADR 0147 Consequences), `docs/specs/canonical-artifact-access-declaration-475.md`
near line 488 (replace the `artifact_target_root` sentence with the staging/backup roles and
ADR 0147).

Verification: Mode: task-test-not-applicable — prose with no executable consumer; the ADR
index gate (`just source-checks`) covers the 0147 row added with the ADR.

Commit `docs: record the declared destination root`.

## Deferrals

None. Follow-up candidates (not deferrals): acquire-gate decode pass-through,
transform-children read root, summary undercount of undecodable tickets.
