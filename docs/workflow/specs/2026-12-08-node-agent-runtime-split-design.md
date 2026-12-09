# voom-node-agent runtime module split (#1023)

## Problem

`crates/voom-node-agent/src/runtime.rs` (2,514 lines) and `runtime_test.rs` (3,244) mix
shutdown budgets, the child-endpoint registry, `AgentRuntime`, heartbeating, the child
coordinator and restart budget, and lease acquisition and execution. Issue #1023 (scope token
`q1023-efbace02`) asks for cohesive submodules under ~800 lines with sibling `*_test.rs`
files, unchanged public and `pub(crate)` paths, and no behavior or timing change.

## Scope

Pure move; no logic, timeout, interval, budget or await-order edit. `runtime/mod.rs` keeps
`ChildEndpoint`, `ChildEndpointRegistry` and `AgentRuntime`, and re-exports every previously
public or `pub(crate)` item. Submodules: `shutdown` (budgets, signal phases, lease settlement,
reap, forwarders), `heartbeat` (node and lease loops, timing helpers), `schedule` (rng,
jitter, key generation), `coordinator` (context, run loop, restart, crash budget, acquisition
poll), `lease` (acquire, validate, run, dispatch, settle), `control_plane` (API trait and
client impl, storage-root bindings). Private items widen to `pub(super)` only where a sibling
uses them; no other signature changes. Tests move beside the module they exercise; shared
fakes and fixtures live in `fakes_test_support.rs` and `fixtures_test_support.rs`. Callers
keep `crate::runtime::X`; no ownership transition, no compatibility path.

### Failure model

- Actors and deployments: node agent on operator hosts; CI.
- Invariants: shutdown ordering, restart budgets, heartbeat cadence, lease transitions, test
  timing parameters (#446) are byte-identical in behavior.
- Accepted failure classes: a missed `pub(super)` widening fails the build, not runtime.
- Covered elsewhere: lifecycle test timing fragility is #446.

## Success

The 74 unit tests of the old `runtime_test.rs` all run, in the new test files, with unchanged
bodies; integration tests pass; `check-test-layout`, clippy and fmt are clean; each new file
is under 800 lines; `voom_node_agent::runtime::{AgentRuntime, ShutdownBudgets,
HeldLeaseGuard}` still resolve.

## Validation

- Public and `pub(crate)` re-exports: task-test-not-applicable: pure relocation with no new
  behavior to drive red; the crate and its integration tests compiling and passing against
  unchanged call sites is the check.
- Moved test bodies: task-test-not-applicable: pure relocation, checked by a normalized
  line-multiset diff against the pre-split files and by equal test counts.
