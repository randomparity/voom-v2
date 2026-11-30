# Operator command to abandon a stranded extraction group (#960)

Frozen authority: issue #960 `WORK:SCOPE` token `q960-debd29bc`. The control-plane operation
is #959's `ControlPlane::abandon_extraction_group`
([design](2026-11-29-extraction-group-abandonment-design.md)); its semantics, refusals and
ordering are settled there and are not changed here. No ADR, no migration.

## Problem

`ControlPlane::abandon_extraction_group(operation_id: u64, expected_generation: u32)` exists,
but no operator surface calls it. `voom artifact recover-commit` on a group member can only
finish the whole group; when the group is not live or a member is unresolved it returns
`CONFLICT` (`extraction recovery requires the entire live prepared operation`, or `extraction
recovery has an unresolved member; no outputs published`), and the group has no operator exit.

## Design

A new subcommand beside `recover-commit`:

```text
voom artifact abandon-extraction-group --operation-id <u64> --dispatch-generation <u32>
```

- `--operation-id` is bounded to `..=i64::MAX` by clap, like `--abort-intent`;
  `--dispatch-generation` parses as `u32`. Either out of range is `BAD_ARGS` (exit 1) before
  the database opens.
- Envelope command: `artifact.abandon_extraction_group`. Success (exit 0):
  `data.extraction_group = { operation_id, dispatch_generation, members: [...] }`, each member
  the existing `CommitArtifactData` shape that `recover-commit` emits, in output ordinal order.
- Failure (exit 2) goes through the existing `emit_voom_error`, so the error code is
  `VoomError::code()` and the message is the control plane's text.

Refusal results. "Distinct" means a distinct code and message pair; the codes are #959's and
adding codes would change the control plane, which #959 owns.

| Case | Code | Message names |
|---|---|---|
| unknown operation | `NOT_FOUND` | the operation id |
| stale generation, repeated abandonment, wrong state | `CONFLICT` | operation id and the requested generation; one shared message, so the runbook's lookup (current state and generation) tells them apart |
| receipt-bearing or otherwise ineligible member | `CONFLICT` | the member intent id |
| live staging pin drifted | `CONFLICT` | the member intent id and "epoch changed" |
| contradictory persisted state | `DB_UNREACHABLE` | the contradiction |

Naming the group. Nothing in the CLI or API reports an extraction operation id or its dispatch
generation. The runbook therefore gives a read-only `sqlite3 -readonly` lookup from an artifact
handle to its operation id, dispatch generation and state. A first-class discovery surface is a
follow-up candidate, not part of this change.

Rejected alternatives:

- **A `--abandon-group` flag on `recover-commit`.** judgment: that command is keyed by an
  artifact handle; the group is keyed by operation id and generation, so every flag pairing
  would need a cross-argument rule.
- **Resolve the group from an artifact handle.** judgment: it needs a new control-plane entry
  point (#959's exclusion) and drops the operator-supplied generation fence.

## Failure model

1. **Actors and deployments:** a local operator running `voom` against the catalog database.
2. **Invariants and assets at stake:**
   - exactly one JSON envelope on stdout for every handler outcome and for the clap range
     errors S4 tests (AGENTS.md CLI contract; generic clap failures are `main.rs`'s);
   - a refusal leaves every member and the operation unchanged (held by #959's transaction).
3. **Accepted failure classes:**
   - the operator must read the catalog directly to learn the arguments (no discovery surface;
     follow-up candidate);
   - stale-generation and receipt refusals share `CONFLICT` and differ only by message.
4. **Covered elsewhere:** abandonment semantics, refusal ordering and atomicity — #959 and its
   control-plane tests; terminal operation state — #958 / ADR 0148.

## Success

1. Abandoning a two-member stranded group prints one `ok` envelope listing both members as
   `failed` in ordinal order; both intents are `aborted`, both records `failed`, the operation
   `abandoned`.
2. An unknown id, a stale generation and a repeated call each print one error envelope
   (`NOT_FOUND`, `CONFLICT`, `CONFLICT`) with exit 2.
3. A group with a member carrying an `applying` receipt prints one `CONFLICT` envelope, and a
   group with an unbound output prints one `DB_UNREACHABLE` envelope; in both, no member intent,
   member record or operation changes.
4. An operation id above `i64::MAX` or a generation above `u32::MAX` prints one `BAD_ARGS`
   envelope with exit 1 and creates no database file.
5. The runbook says when the command applies, how to look up its two arguments, and what each
   refusal means.

## Validation

| Contract | Mode | Evidence |
|---|---|---|
| S1, S2 | focused-test | `artifact_abandon_extraction_group_releases_a_stranded_group` (insta) |
| S3 | focused-test | `artifact_abandon_extraction_group_refusals_change_nothing` (insta) |
| S4 | focused-test | `artifact_abandon_extraction_group_out_of_range_is_bad_args_before_database_open` |
| S5 | task-test-not-applicable | runbook prose; no executable consumer reads it |
