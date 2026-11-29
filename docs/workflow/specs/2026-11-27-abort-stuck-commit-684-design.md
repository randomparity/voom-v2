# Named receiptless intent abandonment (#684)

## Problem and authority

Normal recovery rolls back its abort if successor prepare fails (#665). A retired
source or staging root can therefore keep the slot indefinitely (#684). The issue
explicitly proposes an operator abort-only command; campaign dispatch approves
choosing that bounded remedy. ADR 0139 amends ADR 0074.

## Scope and architecture

Add optional `--abort-intent I` to `artifact recover-commit --artifact-handle-id H`.
Without it, existing recovery is unchanged. With it, call
`ControlPlane::abort_commit(ArtifactHandleId, ArtifactCommitIntentId)`.
The control-plane recovery module remains orchestration owner; existing store APIs
own typed decoding and SQL. No ownership migration or compatibility shim. Add a narrow store membership
capability for abandonment: match extraction outputs by commit record OR handle OR
verification, LEFT JOIN the parent and validate all matched IDs and bindings.
Missing parents or incomplete/inconsistent bindings are Database; intact membership
is refused. The existing full-operation association API remains unchanged.
Add one store lookup for the live location at an exact rooted address, using its
existing unique index and full typed decoding. It preserves visibility of a live
location even when its source version is retired.

One `begin_read_then_write` transaction:
1. Require typed intent I and its commit record; verify handle H and record identity.
2. Read the staging file location, requiring it to exist and match the pinned
   source version and the prepared rooted address in the commit report. Require
   absent proof, matching the prepare writer, before business eligibility checks. A live
   staging location must retain intent.staging_location_epoch and the observation
   time written alongside intent.requested_at; a time mismatch at that epoch is
   Database. Direct retirement preserves that time at the prepared epoch plus one;
   apply the same check there, while allowing later epochs to reflect intervening
   address updates. Use the pinned epoch for retirement CAS, never the newly read epoch. An already-retired row
   must have an epoch greater than the prepared epoch and needs no second retirement;
   check its epoch before eligibility refusals, then use the existing unique live
   rooted-address index to resolve at most one replacement, decode its full row
   and reject the same source version before accepting a retired pin. Reject
   extraction-group association, terminal commit records,
   all intent states except pending/authorized, and either receipt being present.
   An eligible receiptless intent must retain its pre-journal epoch (pending 0,
   authorized 1); a contradiction is Database, preserving the applying fence.
3. CAS-abort I, mark the record failed with a clear operator reason, retire its
   staging file location if live, then commit. Keep the failed record returned
   by mark_commit_failed_in_tx for reporting; no extra record read.
4. Return the existing failed commit report. No successor, path probe or byte IO.

The command does not infer permanence from missing/corrupt data. It explicitly
abandons the named receiptless attempt, including when inactivity is reversible.
Ordinary recovery keeps inherited placement and transactional rollback intact.

## Success criteria

- Retired source and retired/inactive staging root attempts can be explicitly
  failed and released; old node capabilities cannot journal/complete afterward.
- A stale command naming an aborted predecessor cannot abort its successor.
- Receipt-bearing, terminal, wrong-handle and extraction intents fail closed.
- Decoding errors and missing resolved references roll back all effects; staging retirement and
  record failure are atomic with abort, including injected write failure.
- CLI routes the explicit option and emits its existing single JSON envelope;
  omitting the option retains ordinary recovery.

## Global Constraints

Preserve typed IDs, SQLite corruption diagnostics, immediate caller-owned
transactions, sibling unit tests, and the existing CLI envelope/error contract.
No migrations, dependencies, payload changes or control-plane byte operations.
Exclusions: placement redesign (#677), root-retirement policy (#678), node migration (#528),
extraction-group abandonment (#927), authorization-drift terminal-intent cleanup (#928).

## Failure model

Operator abandonment is intentionally irreversible at the intent/record level;
remaining staged bytes stay untouched. The operator must supply the intended ID.
A stale named ID is rejected rather than redirected. Concurrent journaling either
wins before the transaction and prevents abort or loses after it and is fenced.
Receipt-bearing ambiguity never becomes safe merely because a root was retired.
Decoding errors, missing commit records or staging locations, and missing parents
of matching extraction outputs fail with Database and no mutation. The verification
ID is checked as an identity/membership key; its referenced row is not resolved.
A retired staging timestamp without an epoch advance is contradictory persisted
data and fails with Database before mutation. Prepare writes no location proof;
a proof-bearing pin is likewise a contradiction even when observation times match.
Direct retirement advances the epoch once without changing observation time;
a mismatch at that exact epoch is Database. Later retired epochs may legitimately
retain the observation time of an intervening address update.
Unread source/root rows are not classified: this operation consumes no root retirement
state and changes no root policy. Multi-output extraction must retain its group
atomicity; reject individual abandonment. Unrelated placement and retirement
policy gaps remain owned by the exclusions. If existing authorization-drift
cleanup aborts the intent before this command, its pending record remains outside
the new terminal-intent guard; #928 owns that pre-existing cleanup gap.

The persisted staging-location ID is the durable association. Observation time is
a contradiction check, not a unique ID: legitimate rows can share a timestamp.
Coherent substitutions with all available facts matching are not detectable by
these checks; they establish neither database-wide integrity nor byte identity.

Threat model: untrusted CLI IDs and persisted rows reach an irreversible durable
operation. Use typed ID conversion, ownership checks, receipt guards, immediate
serialization and existing repository CAS; do not add filesystem execution.

## Validation

Focused control-plane regressions cover the guards, release, rollback and stale
ID; CLI parsing/routing covers the new option. Run existing normal recovery cases,
then `just ci`, mandatory hooks, and remote CI on the reviewed candidate.

## Operator procedure

Use the exact handle and commit record shown by `artifact show`. If its original
timeout did not retain the intent ID, read it from the database:

```sql
SELECT id, commit_record_id, state FROM artifact_commit_intents
WHERE artifact_handle_id = 3 AND commit_record_id = 21;
```

For a returned intent ID 7, run
`voom artifact recover-commit --artifact-handle-id 3 --abort-intent 7`.
The intent ID (7) differs from the inspected record ID (21). Successful operator
abandonment exits 0 with exactly one envelope: status `ok` and
`data.artifact.state` equal to `failed`. Guard refusals use the normal error envelope.

If stdout is lost after the command commits, inspect the originally selected
commit record in `artifact show`; its failed state and operator-abandonment message
naming the original intent confirm the outcome. Repeating the same intent is safe
and may return Conflict. Retain the original IDs while investigating ambiguity;
selecting a successor requires a fresh operator decision.

Abandonment settles the selected commit. A single-file synthesis producer can
retain its staged operation ledger and reject redispatch with the same operation
key even after availability returns. The command supplies no producer reset.
