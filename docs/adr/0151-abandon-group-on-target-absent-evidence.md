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
- its supplemental receipt is exactly `outcome_unknown` with reason
  `target_absent_no_temp_sibling`. The supplemental slot holds the owner's latest
  re-observation. The store writes it only on a `recovery_required` intent and overwrites it on
  each poll (`append_supplemental_receipt_in_tx`).

The original receipt is not consulted. Any other supplemental is refused, and so is a
receipt with no supplemental: `applied`, `mismatched`, the temp-sibling variant, or a bare
`applying`. The same transaction then settles admitted members as it settles receiptless ones
today. Each intent is aborted (the fence is cleared), each record is failed, staging pins still
live at their pinned epoch are retired, and the operation becomes `abandoned` with its targets
released.

**What fences acting on a past observation.**

- `begin_read_then_write` (ADR 0083) takes the write lock before the first read, so no receipt
  write lands between the eligibility check and the abort.
- No route grants byte work to a `recovery_required` intent. The store accepts `applying` only
  on an `authorized` intent with no receipt (`record_receipt_in_tx`), and authorize requires
  `pending`. The agent only re-observes a `recovery_required` member (`drive_commit_group`).
  Completion needs the fence, and abort clears it (`mark_aborted_in_tx`).
- The node runs one sequential commit coordinator (`run_commit_coordinator`), so its own
  re-observation never overlaps its own promotion. Promotion copies through a temp sibling
  before it links the target (`promote_staged_bytes`). A copy in flight is visible as the
  temp-sibling variant, which stays refused.

Nothing in voom stops a stale OS process. Activating a new incarnation ends the old one's
control-plane identity (`remote_activate`), but it does not stop the process. The
remaining control is ADR 0074's premise, which standalone recovery already relies on: a process
that journaled `applying` and stopped reporting is dead. The runbook backs this premise up by
having the operator stop the owning agent and confirm no older process for the node is alive.
The observation is also only as reliable as the root's mount: an empty mount point reads as an
absent target, so the runbook has the operator confirm the root is mounted. Bytes that appear
after the last poll are not seen by the abandon, whether from a stale process, a remount or
another writer. The re-extracted operation's promotion finds them: matching bytes converge as
`applied`, and differing bytes are reported `mismatched` for the operator. The failure is
closed and no bytes are lost.

**ADR 0150's premise, qualified.** ADR 0150 says an abandoned group never wrote target bytes.
After this decision it reads: when the group was abandoned, the owner's latest observation found
every receipt-bearing member's target path empty. This is the form re-extraction depends on. A
member whose original receipt is `applied` and whose target was later observed absent had its
bytes removed outside voom.

**Staging.** As for receiptless members, the pin is retired and the staged bytes stay on the
node with no catalog row. ADR 0139's abandonment "touches no bytes", and this path adds none.

## Consequences

- A group stranded by a stop during promotion can be abandoned once each receipt-bearing
  member has been re-observed with the target absent, and its source can then be re-extracted.
- A group with a member whose target holds bytes (`applied` or `mismatched` latest evidence),
  or has a temp sibling beside it, stays refused. The runbook gives the manual step: move the
  file out of the library root, or remove a dead copy's sibling, then wait for the next
  re-observation.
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

## Later decision: a refused member does not keep the group (2026-12-27, #1370)

When the control plane refuses the authorization of a member, it aborts that intent and leaves the commit
record open. The group could then never finish, and abandonment refused it because one member was terminal.

A member without receipts whose intent is `aborted` is now admitted. Its intent stays as it is; its record
fails and its staging pin is retired with the others. A `completed` member, and an `aborted` one with a
receipt, are still refused.

Not solved: once the lease of the job has ended, the agent can no longer re-observe a target. A group with a
started member that has no such report by then can be neither finished nor abandoned.

## Later decision (2026-12-27): a started member does not keep the group once the lease has ended (#1370)

The section above left one group that could be neither finished nor abandoned. Completion and every
re-observation pass the lease and incarnation check of the job, so after the lease has ended no report can
be filed, not by a restarted agent either.

- A member that is not `completed` or `aborted` is now admitted on any receipts when its verification names
  a remote job whose lease is not `held` or has expired. This is the condition ADR 0139 uses for a
  standalone commit. While the lease is held the rules above stand. A group whose verification names no
  job keeps the rules above.
- No file is touched, and no target is declared absent. For each member that had started the command
  warns that a file can be at its target and prints the path. This includes a member whose target was
  reported absent, because a root that is not mounted looks the same.
- ADR 0150's premise no longer holds for such a member: an abandoned group may have written its target.
  Re-extraction stays safe because promotion installs without replacing: equal bytes converge as `applied`
  and other bytes are reported `mismatched`.
- The manual steps above that restart the owning agent do not work: the restarted agent has a new
  incarnation, which the check refuses. The runbook replaces them.

Rejected:

- **Let a restarted agent re-observe after the lease has ended.** judgment: it loosens the fence on every
  commit route and only helps while the node can be reached.
- **Delete the target files.** judgment: a receipt does not prove what is at the path now.

No schema, protocol or command change.
