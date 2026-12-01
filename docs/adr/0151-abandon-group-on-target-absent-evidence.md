# ADR 0151: Abandon an extraction group on target-absent evidence

## Status

Accepted

## Context

#959 lets an operator abandon a stranded extraction group only when no member carries a
receipt. A node that stops during group promotion leaves a member with an `applying` receipt.
Group recovery then marks every member `recovery_required`, and the storage owner re-observes
each one on every poll, filing a supplemental receipt. Every group recovery attempt after that
fails, abandonment refuses the receipt, and the operation, its target reservations, commit
slots and staging pins stay held (#983). This also happens to a receiptless member, because a
re-observation gives it a supplemental receipt too.

ADR 0074 already treats one supplemental as positive not-applied evidence: `outcome_unknown`
with reason `target_absent_no_temp_sibling`. Standalone recovery aborts on it and prepares a
new generation. The operator chose on 2026-12-01 to let abandonment use the same evidence
(issue #983, Option A).

## Decision

`abandon_extraction_group` admits a member when one of these holds:

- it is receiptless and meets today's rules (ADR 0139, #959); or
- its intent is `recovery_required` and its supplemental receipt (the latest re-observation,
  overwritten on each poll) is exactly `outcome_unknown` with reason
  `target_absent_no_temp_sibling`.

The original receipt is not consulted. Any other supplemental is refused, and so is a
receipt with no supplemental: `applied`, `mismatched`, the temp-sibling variant, or a bare
`applying`. The same transaction then settles admitted members as it settles receiptless ones
today. Each intent is aborted (the fence is cleared), each record is failed, staging pins still
live at their pinned epoch are retired, and the operation becomes `abandoned` with its targets
released.

**Acting on a past observation is fenced:**

- `begin_read_then_write` (ADR 0083) serializes the decision with every receipt writer. Each
  re-observation bumps `intent_epoch`, and the abort compare-and-sets on that epoch. A newer
  observation therefore either lands before the read, and is judged, or fails.
- No route grants byte work to a `recovery_required` intent. `applying` requires an
  `authorized` intent with no receipt, authorize requires `pending`, and the agent only
  re-observes a `recovery_required` member. Completion needs the fence, and abort clears it.
- The bytes a process wrote before it stopped are what the re-observation sees. The node
  runs one sequential commit coordinator, so its own re-observation never overlaps its own
  promotion. A new incarnation's activation ends the previous one (ADR 0074). Promotion copies
  through a temp sibling before it links the target, and a copy in flight is visible as the
  temp-sibling variant, which stays refused.

What remains is ADR 0074's premise, which standalone recovery already relies on: a process
that journaled `applying` and stopped reporting is dead. If that premise fails and such a
process links its bytes after the abandon, the re-extracted operation's promotion finds them.
Matching bytes converge as `applied`, and differing bytes are reported `mismatched` for the
operator. The failure is closed and no bytes are lost.

**ADR 0150 still holds in the form it uses.** Re-extraction needs the released targets to hold
no bytes from the abandoned operation. A member with an `applying`, `mismatched` or
`outcome_unknown` original never linked its target: promotion reports `mismatched` only before
it links, and a later `outcome_unknown` cannot follow `applied`. A member whose original is
`applied` and whose target was later observed absent had its bytes removed outside voom. In
both cases the owner's latest observation found the target path empty.

**Staging.** As for receiptless members, the pin is retired and the staged bytes stay on the
node with no catalog row. No path deletes them today (ADR 0139).

## Consequences

- A group stranded by a stop during promotion can be abandoned once each receipt-bearing
  member has been re-observed with the target absent, and its source can then be re-extracted.
- A group with a member whose target holds bytes (`applied` or `mismatched` latest evidence)
  stays refused. The runbook gives the manual step: move the target file out of the library
  root and wait for the next re-observation.
- The refusal text names the admitted evidence, so the CLI refusal snapshot changes.
- No schema, event or protocol change.

## Considered & rejected

- **B: group recovery consumes the not-applied outcome and re-prepares the group at a new
  generation.** judgment: a member that already applied collides with the new attempt, and a
  partial group re-prepare is a new state machine. Rejected by the operator.
- **C: abandon with a per-member disposition that leaves applied bytes in place.** judgment:
  it leaves target files the catalog does not track and breaks ADR 0150's premise. Rejected by
  the operator.
- **Also require the original receipt not to be `applied`.** judgment: the target is absent
  either way. Refusing would leave a group with a vanished applied member stranded, and the
  operator rule names only the latest evidence.
- **Admit the temp-sibling variant.** verified: `promote_staged_bytes` in
  `crates/voom-node-agent/src/commit.rs` (main at da972a55) creates the temp sibling before it
  links the target. A sibling can therefore mean a copy still in flight.
- **Do nothing.** judgment: the group, its target reservations and its staging pins stay held
  forever. The only exit is an unsupported manual copy.
