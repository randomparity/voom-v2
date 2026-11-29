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
