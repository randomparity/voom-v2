# Record verification rejection before lease settlement

## Problem

A detached failure report can lose a race to lease settlement. Recovery may then see an
interruption where a changed movie group required a new inventory (#1458).

## Scope and success

The owner scan pump already owns session termination under [ADR 0077](../../adr/0077-owner-node-scan-execution.md).
For a failure tied to a session with verification scope, await the existing failure request
before returning for settlement. An acknowledged rejection must already be readable as a
failed session with its bounded reason when the pump returns (C1). Keep the frozen request
and incarnation, session and operation key across retries.

Give the whole call, including retries, one HTTP attempt's time budget (C2). A timeout
per attempt alone leaves unbounded clients waiting indefinitely. Return the original
failure class, reason and evidence even if delivery fails. Keep full and inventory
traversals detached (C3). No caller migration or new lease logic is needed.

## Failure model

- **Actors and deployments** — Authenticated owner agent, local scan child and remote control plane.
- **Invariants and assets at stake** — Preserve acknowledged session evidence and bounded settlement delay.
- **Accepted failure classes** — Without acknowledgement, delivery remains uncertain so settlement can proceed.
  Failures without a session have no safe report target.
- **Covered elsewhere** — Runtime lease fencing and cancellation can preempt the pump.
  #1337 owns storage, #1459 admission and recovery, #1328 grouping, #1338 drains and #1330 experiments.

## Trust boundaries

No new or widened access. Reuse the ticket scope decoder only to choose when to wait.
A malformed scope cannot select verification. The existing owner route checks identity
and receives the same UTF-8 reason prefix of at most 1024 bytes from the agent.
Worker errors confer no authority. This change leaves publication checks to the control plane.
