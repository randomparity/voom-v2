# #938 implementation plan

Base: main. Scope: q938-58cb325a. Complexity M; full-spec denominator 250 changed lines from live issue/main assessment. One implementation task. Expected implementation size: 180–240 changed lines.

1. Add focused store regressions in tickets_test.rs and leases_test.rs for offset/boundary eligibility and future-corrupt-row isolation; add a first-pull remote regression in remote_execution/mod_test.rs with a higher-priority negative-offset future control. Verification: focused-test, expected red omitted candidate or rejected due acquisition; green `cargo test -p voom-store offset_eligibility` and `cargo test -p voom-control-plane remote_acquire_positive_offset`.
2. Keep existing SQL candidate predicates/order except textual time; decode eligibility before instant filtering and decode full due rows afterward. Check decoded eligibility before lease mutations inside existing transactions; retain other guards. No ownership transition or obsolete public path.
3. Verify store execution and remote suites, `just fmt-check`, `just lint`, hooks, then assembled candidate `just ci`. Independent branch review includes precision, validation/failure ordering and acquisition guard preservation. Design prose has task-test-not-applicable because no executable consumer treats prose as a contract.
