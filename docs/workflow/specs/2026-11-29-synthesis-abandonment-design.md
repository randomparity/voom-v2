# Reconcile the staged synthesis producer on commit abandonment (#936)

Frozen authority: issue #936 `WORK:SCOPE` token `q936-e97eddb2`.

## Problem

A synthesis producer (`audio_synthesis_operations`) moves `planned → staged` when its
owner completion is staged, and binds `verification_id`, `artifact_handle_id`,
`artifact_location_id`, `staging_path` and the companions' result columns. Only
`finalize_in_tx` leaves `staged`. Two paths confirm abandonment of a receiptless
standalone commit and both settle through `settle_receiptless_in_tx`
(`artifact/commit/recovery.rs`): operator `abort_commit` (ADR 0139) and the #928
authorization-drift settlement (`settle_pending_on_drift_in_tx`). Neither touches the
producer, so it stays `staged` with its claim on the old lease, and admission
(`admit_synthesis_in_tx`) refuses every later request for the same key forever.

## Decision

Reset the producer to `planned` with the next dispatch generation, inside the same
transaction that aborts the intent and fails the record.

The hook is `settle_receiptless_in_tx`: it is the single helper both abandonment paths
call, and it only runs after the ADR 0139 receiptless gates passed. A commit with a
receipt, a supplemental receipt, an `applying` fence, or a later epoch never reaches it,
so an ambiguously applied attempt keeps its producer `staged` and admission keeps
refusing it. Recovery's not-applied path (`abort_and_reprepare_report`) prepares a
successor record for the same verification in the same transaction; the producer stays
bound to that verification and is not reset. `abort_prepared_after_hook_failure` is the
local-commit test hook and has no owner-media producer.

Store transition `SqliteAudioSynthesisOperationRepo::reset_abandoned_in_tx(tx,
verification_id, artifact_handle_id, source_file_version_id) -> Result<(), _>`:

- No producer bound to `verification_id` → no write (not a synthesis commit).
- The bound producer must be `staged`, carry the same handle and source version, have
  no `commit_record_id`, result identity or lineage, and have a `terminal` dispatch
  attempt at its current generation whose `staging_path` equals the producer's. Any
  other shape contradicts a pending receiptless commit and is a database error, which
  rolls back the whole settlement (operator abort fails; drift settlement rolls back to
  its savepoint and the intent stays pending).
- Otherwise, clear every companion result column, then set `state = 'planned'`,
  `dispatch_generation = generation + 1` (checked; overflow is a database error), and
  clear the claim, staging, expected facts, worker result, handle, location,
  verification and probe columns, compare-and-set on `(id, 'staged', generation,
  verification_id)`.

The old generation's attempt row stays `terminal` as the durable history; its retained
staged bytes and staging pin outcome are unchanged from ADR 0139. Admission's existing
gate then admits a fresh generation (`planned`, no attempt at the new generation) with
a new directory `generation-<n+1>`; a second request for that generation still refuses.
Admission runs once per acquired lease (`remote_acquire`), so a retry always arrives on a
new lease and a new dispatch idempotency key.

### Readers of the superseded lease

Clearing the claim detaches the producer from the old lease. Two readers of that lease
must report the abandonment as a conflict rather than corruption:

- `PendingMedia::wait` checks the commit's `failed`/`aborted` state before
  `guard_binding_in_tx`; a stopped publication returns the existing
  "owner media publication stopped" conflict.
- `resolve_in_tx` (synthesis branch): when no producer is claimed for the lease but a
  `terminal` dispatch attempt of that lease sits below its producer's current generation
  (`SqliteAudioSynthesisOperationRepo::lease_attempt_superseded_in_tx`), return a
  conflict. Quarantined or active attempts of an advanced generation keep the existing
  database error, so their ambiguity is not reported as a completed abandonment.

### Considered and rejected

- **New terminal `abandoned` state.** judgment: needs a STRICT-table rebuild migration
  (state CHECK in `migrations/0001_schema.sql`), which this change was not assigned, and
  a terminal row would still need a reset path for the retry the issue requires.
- **Keep the old claim until the old lease expires.** verified: `claimed_for_lease_in_tx`
  derives `expected_generation` from the producer, so the old lease's waiter would find
  no attempt at the new generation and `guard_binding_in_tx` returns a database error
  (`audio.rs`, fe9c9dab).
- **Reconcile lazily at admission.** judgment: admission would have to re-derive commit
  abandonment from intent and record rows, duplicating ADR 0139 validation outside its
  owner.

An ADR was not written: the dispatch assigned no ADR number. This section is the record.

## Failure model

1. Actors and deployments: operator running artifact `recover-commit --abort-intent`; owner node
   agent calling authorize (drift) and completion; workflow admission at lease acquire.
   Single control-plane SQLite deployment.
2. Invariants: at most one encoder per producer generation; no publication for an
   abandoned generation; a producer is `staged` only while its commit can still apply.
3. Accepted: retained staged bytes of the abandoned generation are not deleted (ADR 0139
   retains prepared artifacts). A corrupt producer blocks abandonment with a database
   error rather than settling partially. The waiter's stopped-state check now precedes
   the binding guard for extraction commits too: a stopped commit reports the stop even
   when its binding is also corrupt; the stop is terminal for that waiter either way.
4. Covered elsewhere: extraction-group abandonment (#927); drift slot release (#928);
   ambiguous-attempt resolution tooling (none, operator-approved exclusion).

## Success

1. Abandonment through either path resets the bound producer atomically with the intent
   and record settlement; rollback leaves all three unchanged.
2. After reset, admission for the same key dispatches generation n+1 once; a repeated
   request for that generation refuses.
3. An attempt with a receipt keeps `abort_commit` refused, the producer `staged`, and
   admission refusing.
4. The superseded lease's waiter and completion return conflicts.

## Validation

- focused-test (store): an unbound verification succeeds and writes nothing —
  `audio_synthesis_operations_test.rs`.
- focused-test (Success 1, 3): `abort_commit` reset with every cleared column and the
  retained terminal attempt; rollback of intent, record and producer on a contradictory
  producer; receipt refusal keeps the producer staged; the drift settlement helper
  resets — `commit/mod_test.rs`.
- focused-test (Success 2, 3, 4): owner-published commit with a producer admitted through
  `admit_in_tx`: admission refuses while staged, waiter conflict and completion conflict
  after abort, re-admission dispatches generation 1, a repeated request refuses —
  `publication/mod_test.rs`.
