# ADR 0139: Operator abort of a named receiptless commit intent

## Status

Accepted

## Context

Issue #684 identifies a recovery deadlock introduced by #665's atomic abort and
successor prepare: retired source versions or unavailable staging roots can prevent
prepare indefinitely. The old intent then holds its commit and lease slots.
Root inactivity is reversible, so availability alone does not prove permanent loss.

## Decision

Amend ADR 0074 with an explicit operator abandonment path:
`artifact recover-commit --artifact-handle-id H --abort-intent I`.
The named intent must belong to H, be pending or authorized, carry neither original
nor supplemental receipt, and belong to no multi-output extraction operation.
Check membership using all surviving commit, handle and verification bindings;
missing parents or broken bindings remain database errors.
In one caller-owned immediate transaction, read and validate the durable intent,
commit record and staging location; reject mismatched identity or unsafe state;
validate its prepared rooted staging address and fence live retirement using the
intent’s pinned staging epoch; a retired pin must have advanced beyond that epoch
and have no live replacement at the prepared address for that source version.
Check the retired-epoch contradiction before receipt/group eligibility refusals.
An unchanged live pin must also retain the observation time written with its intent
at prepare; a differing time contradicts that association and is a database error.
Direct retirement preserves that time while advancing the epoch once, so the same
check applies at the prepared epoch plus one. A later retirement epoch can reflect
an intervening address update and does not carry that unchanged-time guarantee.
Prepare writes no location proof. A proof-bearing pin contradicts that writer and
is a database error before eligibility refusals.
Resolve any live replacement with one indexed rooted-address lookup, decoding its
full row before comparing its version.
Require the current pre-journal epoch (pending 0, authorized 1) as well as absent
receipts: a surviving later epoch contradicts a lost receipt and is a database error.
CAS-abort the intent, fail its commit record with an operator-abandonment reason,
and retire its rooted staging location. Return the failed record through the
existing report/envelope. No successor is prepared and no bytes are touched.

The intent ID binds a delayed command to that generation: a successor has a
different ID. The immediate transaction serializes receipt journaling and recovery;
the repository's epoch CAS remains the final mutation gate. Decoding errors and
missing references resolved by this operation—the intent's commit record, staging
location and each matching extraction output's parent—are database errors, never
evidence of retirement. The verification ID is an identity and membership key;
this operation does not resolve its referenced verification row.
Normal recovery remains atomic abort-and-reprepare, retaining placement intent.

## Consequences

An operator can release slots for permanently unusable work and explicitly abandon
other receiptless work. This is a deliberate terminal failure, not a successful
publication. Receipt-bearing and extraction-group recovery remain unchanged.
The durable intent's staging-location ID remains the association being validated.
Address, version, epoch, absent proof and observation time supply consistency
checks, not an independent immutable generation identifier. Legitimate distinct rows can share
a timestamp, including under a coarse or manually controlled clock. Matching
timestamps therefore do not prove identity, and these checks cannot detect a
coherently substituted association whose available facts all agree. The command
does not establish full database integrity or physical byte identity.
No schema, durable payload, filesystem authority or root-retirement policy changes.
Extraction-group abandonment is separately owned by #927.

## Considered & rejected

- **Automatic permanent-error fallback.** judgment: lifecycle inactivity is often
  reversible; classifying prepare error text would couple recovery to incidental
  diagnostics, while a typed permanent-failure taxonomy broadens this bounded fix.
- **Abort whichever intent is current for the handle.** judgment: a delayed command
  could abandon a newly prepared successor that the operator never inspected.

## Later decision: a started commit can be given up when its lease has ended (2026-12-27, #1370)

A commit that the node had started, so with a receipt or in `recovery_required`, was refused here. When the
lease of its job had ended, the completion was refused as well (ADR 0074), so the commit could be neither
finished nor abandoned, and its staging location blocked every later run of the same source version.

- `--abort-intent` accepts a started standalone commit if its verification names a remote job and the
  lease of that job is not `held` or has expired. This is the condition on which completion refuses it.
- The effects are the same as for a receiptless commit: the intent is aborted, the record fails, the staging
  location is retired, and no bytes are touched.
- The new file can be at the target path. The report says so and the command prints the path in a warning.
  The catalog does not record the file. The operator must delete it or move it before the policy runs again,
  because a rerun of an added audio track reuses its target path and refuses other bytes there.
- While the lease is held, the commit can still be finished, so the command refuses it. A started commit
  without a remote job stays refused too.
- The check of the pre-journal epoch applies only to a commit that has not started.

Rejected:

- **Finish the commit although its lease has ended.** judgment: chosen against by the operator; it would
  publish a result for a job that has already failed and that another run can have replaced.
- **Delete the new file.** judgment: the receipt does not prove what is at the path now, and VOOM does not
  delete files that it does not record.

## Later decision (2026-12-27)

A rerun of an added audio track no longer reuses the target path, so the operator does not have to delete or
move the file that was left before the policy runs again. Each dispatch generation after the first publishes
to a folder of its own (ADR 0043).
