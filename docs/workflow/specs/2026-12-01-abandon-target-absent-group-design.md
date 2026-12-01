# Abandon an extraction group on target-absent evidence (#983)

Frozen authority: issue #983 `WORK:SCOPE` token `q983-c2e90d44`. Decision:
[ADR 0151](../../adr/0151-abandon-group-on-target-absent-evidence.md), which uses
[ADR 0074](../../adr/0074-fenced-node-local-commit-intents.md)'s resolved-not-applied evidence. It
builds on #959 ([spec](2026-11-29-extraction-group-abandonment-design.md)) and
[ADR 0150](../../adr/0150-reextract-after-abandoned-extraction.md). The operator chose Option A on
2026-12-01.

## Problem

A node that stops while it promotes a group leaves a member with a node receipt. Group recovery
then refuses the group for good, and `abandon-extraction-group` refuses any receipt-bearing
member, so the operation, its target reservations, slots and staging pins stay held. A
receiptless member that the agent has re-observed also carries a supplemental receipt, so the
same refusal hits groups that had no receipt at all when recovery began.

## Design

One change, in `require_abandonable_member` (`crates/voom-control-plane/src/artifact/commit/recovery.rs`):

The member is eligible when its record is `pending` or `recovery_required`, its intent is
`pending`, `authorized` or `recovery_required`, and either both receipt slots are empty or the
supplemental slot holds exactly `CommitReceipt::OutcomeUnknown` with reason
`RESOLVED_NOT_APPLIED_REASON`. The store writes a supplemental only on a `recovery_required`
intent, so no state conjunct is needed. The existing staging-epoch check is unchanged. The refusal becomes:

`extraction member intent {id} is not abandonable: it must be a pending, authorized or
recovery_required commit that is receiptless or whose latest re-observation found its target
absent with no temp sibling (state {state}, receipt {r:?}, supplemental {s:?})`

`r` and `s` are `CommitReceipt::kind_str` options. Everything else in `abandon_extraction_group`
stays as it is: the fence, the contradiction pass (including `require_pre_journal_epoch`, which
already skips receipt-bearing intents), `abandon_operation_in_tx` and `settle_receiptless_in_tx`
(abort with epoch CAS, fail record, retire pin live at its pinned epoch). No schema, event,
protocol or node-agent change.

The runbook (`docs/runbooks/operator-node-agent.md`) changes in four ways. The agent stays up for
one poll after the refusal. The receipt-refusal row stops pointing at `recover-commit` and
routes by supplemental kind. Manual procedures cover a `mismatched` member and a mixed group with
an `applied` member: move the target out of the library root and re-observe. A short note
covers the temp-sibling case.

## Failure model

1. **Actors and deployments:**
   - a local operator running `voom artifact abandon-extraction-group` against the catalog;
   - storage-owner node agents filing re-observations, or receipts for other intents, at the same time.
2. **Invariants and assets at stake:**
   - no group is abandoned while the owner's latest observation of a member's target found bytes
     or a temp sibling;
   - group atomicity (#959) and the generation fence (ADR 0148) are unchanged;
   - when a group is abandoned, the owner's latest observation found every receipt-bearing
     member's target path empty (ADR 0150's premise as ADR 0151 qualifies it).
3. **Accepted failure classes:**
   - target bytes that appear after the last poll, whether from a process that journaled
     `applying` and is still alive, an empty mount point later remounted, or another writer.
     The abandon cannot see them; ADR 0074's dead-process premise and the runbook's
     stop-confirm-mount steps make them unlikely, and re-extraction's promotion fails closed as
     `applied` or `mismatched` (ADR 0151);
   - groups whose latest evidence is `applied`, `mismatched` or the temp-sibling variant stay
     refused (operator exclusions); the runbook names the manual step;
   - staged bytes of abandoned members stay on the node uncatalogued, as for receiptless
     abandonment today (ADR 0139).
4. **Covered elsewhere:**
   - serialization with receipt writers: `begin_read_then_write` (ADR 0083) and the intent epoch CAS;
   - re-plan key walk and target release: ADR 0150 store tests.

## Success

1. A group in recovery whose member 1 carries an `applying` receipt and member 0 none, and
   whose owner then re-observed both targets absent (real node routes), is abandoned: both
   intents `aborted`, both records `failed`, both pins retired, operation `abandoned` with no
   claim, both outputs `target_reserved = 0`.
2. Member 0 in S1 is a receiptless `recovery_required` intent carrying only a target-absent
   supplemental, the shape the agent produces for an unaffected sibling; it is admitted.
3. A group with member 1 refused, and nothing changed, when member 1's evidence is any of:
   `applying` with no supplemental; supplemental `mismatched`; supplemental `applied`; the
   temp-sibling `outcome_unknown` variant; an original `applied` receipt with no supplemental.
4. The CLI refusal snapshot shows the new text.

## Validation

| Contract | Mode | Evidence |
|---|---|---|
| S1 | focused-test | `abandon_extraction_group_admits_target_absent_member` |
| S2 | focused-test | same test, member 0 |
| S3 | focused-test | `abandon_extraction_group_refuses_receipt_bearing_or_drifted_member` (cases extended); one controlled fault per refusal arm (plan Task 1 step 6) |
| S4 | focused-test | `voom-cli` `artifact_abandon_extraction_group_refusals_change_nothing` snapshot |
| Runbook | task-test-not-applicable | operator prose; no executable consumer reads it |
