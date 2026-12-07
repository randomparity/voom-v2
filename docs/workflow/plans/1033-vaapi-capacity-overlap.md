# Implementation plan — #1033

Expected implementation size: 150–250 changed lines (M). Branch: fix/vaapi-capacity-overlap-1033.
BASE_BRANCH: main. Guardrails: `cargo test -p voom-ffmpeg-worker vaapi`, `just fmt-check`,
`just lint`, `just source-checks`, final `just ci`. No owned deferrals at design entry.

## Task 1: Shared helper
Move `progress_reports_frame` to `preflight/process.rs` (`pub(super)`); import in
`videotoolbox.rs`. Verification: `cargo test -p voom-ffmpeg-worker videotoolbox` unchanged green.

## Task 2: All-live capacity probe
Modify `preflight/vaapi.rs`: refactor `vaapi_encode_probe_command` to share its encoder arguments
with a new `vaapi_capacity_command`; rewrite `prove_vaapi_capacity` per the spec.

## Task 3: Deterministic tests
Modify `preflight/vaapi_test.rs`: stub exposes `$progress`; tests for overlap-pass, early-exit,
never-live; adapt the busy/expiry tests. Red proof: run new tests against the old probe.

## Task 4: Docs
Resolve `docs/debt/0002` banner; update the runbook paragraph.
