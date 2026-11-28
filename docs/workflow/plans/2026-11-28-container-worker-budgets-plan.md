# Container worker budgets implementation plan

Expected implementation size: 1100–1700 changed lines (L).
The original upper estimate undercounted expanded Rust formatting, fault-path regressions,
and immediate strict fixture constructors. The observed implementation is about 1,400 changed
lines across the same approved components; no scope or design denominator changes.
Authority: #907 WORK:SCOPE q907-a5edf49d; operator decision: “Use per-worker configuration so one node can mix native and container workers”.
BASE_BRANCH: main; branch: feat/container-worker-budgets-907. Guardrails: focused cargo tests,
`just acceptance-bootstrap-selftest`, `just container-unit-check`, `just fmt`, `just lint`,
`just check-adr-index`, required precommit hooks and final `just ci`.
No deferrals. No new retries. No migrations or manifest edits.

## Task 1 — shared selected launcher budgets

Files: worker-protocol `src/startup.rs`, `src/startup_test.rs`.
Interfaces: new `MediaToolProfile` (Default, Deserialize, Copy, Eq), `as_str(self)`,
`parse(value: Option<&std::ffi::OsStr>, name: &'static str) -> Result<Self, WorkerStartupError>`,
`from_env(name: &'static str) -> Result<Self, WorkerStartupError>`,
`command_timeout(self, native: Duration) -> Duration`; shared `CONTAINER_MEDIA_COMMAND_TIMEOUT`;
`ffmpeg_startup_timeout(ffmpeg: MediaToolProfile, ffprobe: MediaToolProfile, native: Duration) -> Duration`;
`ffprobe_startup_timeout(profile: MediaToolProfile, native: Duration) -> Duration`.
Consumers use `voom_worker_protocol::startup` without new crate dependencies or root exports.
Verification: Mode: focused-test. `startup_test.rs` parsing/default/native/mixed budget cases;
red: old code lacks profile policy and cannot enclose the launcher bound;
green: `cargo test -p voom-worker-protocol --lib startup`.
Implementation:
```rust
pub const CONTAINER_MEDIA_COMMAND_TIMEOUT: Duration = Duration::from_secs(90);
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaToolProfile { #[default] Native, Container }
// Native maps to caller's existing bound; Container maps to 90 seconds.
// FFmpeg readiness = 4*selected FFmpeg preflight + selected ffprobe preflight + 5s
// only if either tool is container; both-native returns the caller's native bound.
// ffprobe readiness = selected version probe + 5s for container, native otherwise.
```
Keep the original exported ffprobe native constants intact. Invalid/non-Unicode selectors
return WorkerStartupError with the variable name and actionable native/container vocabulary.

## Task 2 — workers consume selected bounds and preserve failures

Files: ffmpeg-worker `src/preflight.rs`, `src/preflight_test.rs` and preflight/process.rs/tests;
ffprobe-worker `src/ffprobe.rs`, `src/ffprobe_test.rs`.
Interfaces: task 1 policy; existing `FfprobeConfig::from_process_env/from_env_pairs` and
`preflight_with_paths` public signatures remain. FfprobeConfig stores the selected execution
bound. Only preflight_from_process_env reads selectors; preflight_with_paths remains native.
The selected private runner carries typed FFmpeg profile separately from both clock Durations.
Preflight's five commands receive selected per-tool timeouts via command_output_within;
accelerator-specific command_output keeps the original 15-second bound.
Verification: Mode: focused-test. ffmpeg optional-help timeout returns an error naming
`muxer=matroska`; successful help missing the option returns pcm_wavex=false; native exit
failure keeps its warning. Both mixed orientations of a nonzero help exit pin FFmpeg-owned error policy.
ffprobe env-pairs select native/container version and probe limits, reject unknown/non-Unicode
values after a binary pair before spawning, and a verbose failing version child retains its
exit diagnostic within a short injected timeout.
Red: a timed-out help command returns a ready capability report; green:
`cargo test -p voom-ffmpeg-worker --lib preflight` and
`cargo test -p voom-ffprobe-worker --lib ffprobe`.
Implementation: introduce a private preflight runner accepting the two explicit command
Durations so a real shell fixture can time out at milliseconds in a test, while the public
entry point supplies the selected profile policy. Inspect the raw optional-help I/O error
before command_text loses its kind; propagate TimedOut and container failure, retain the
native non-timeout warning fallback. Reject container+accelerator before probing hardware.
In FfprobeConfig, parse both bin and profile from provided pairs without reading ambient
state, then supply profile.command_timeout(FFPROBE_VERSION_TIMEOUT) to version detection and
profile.command_timeout(30s) to run_ffprobe_json. Drain version stdout/stderr concurrently
with child polling; detach drain threads on timeout, retain existing kill/reap diagnostics,
and bound retained bytes while continuing to drain: stdout prefix for version parsing and
stderr tail for the final diagnostic, with a truncation marker. Accept a version token whose
end is proven by retained whitespace or actual EOF; reject only a token whose end is unknown
because truncation cuts it. Test both sides of the delimiter and retained size independently
of verbose input size and preserve the final error. Add a zero-exit version helper whose
descendant holds stderr past the injected deadline, asserting timeout before descendant exit.
Existing timeout diagnostics keep their labels. The FFmpeg process helper also keeps the
same absolute deadline through output EOF after child exit; a zero-exit muxer helper with a
descendant-held pipe must yield its labeled timeout, not an empty success.
Pin VOOM_FFPROBE_PROFILE=native in tests/probe_worker.rs delayed/hung native fixture and run
that focused integration test from a parent configured with the container selector.

## Task 3 — carry typed profiles through node and local startup

Files: node-agent `src/config.rs`, `src/config_test.rs`, `src/child.rs`, `src/child_test.rs`,
`src/runtime_test.rs` (production runtime unchanged), and immediate fixture constructors that need default
fields; control-plane
`src/local_worker.rs` and its sibling tests.
Interfaces: WorkerDependencyPaths adds default-native `ffmpeg_profile`, `ffprobe_profile`;
ChildSpec already owns WorkerDependencyPaths and remains the typed transport. No intermediate
primitive profile reconstruction. Local startup captures task 1 profiles before registration
and carries them to spawn and finish_startup.
Verification: Mode: focused-test. Parse default, mixed and invalid dependency profiles;
reject container without path and container+accelerator; spawn two real test children whose
returned observation proves native/container selectors are independent across env_clear.
Check selected startup helpers with native accelerator contracts unchanged. Local capture
tests verify invalid selectors leave stale rows untouched, captured mixed selectors override
conflicting ambient values at spawn, and unrelated mkvtoolnix ignores media selectors.
A real mixed native/container group receives a stop while held before readiness, preserves
the queued signal, then completes startup and normal deactivation once released. Red: parsed
profile fields rejected or child sees no selector; green:
`cargo test -p voom-node-agent --lib` and
`cargo test -p voom-control-plane --lib local_worker`.
Implementation: use profile.as_str() beside each present media dependency path only; choose FFmpeg
readiness when ffmpeg_bin exists, ffprobe readiness when only ffprobe_bin exists; unrelated
workers retain STARTUP_TIMEOUT. Add profile validation beside validate_dependency_path.
For local FFmpeg launch, read only the two narrow selectors, reject container acceleration,
before recovery/self-heal. For container selection also reject an inherited NVIDIA, VAAPI
or VideoToolbox device selector before recovery/self-heal; do not silently clear it. Test
that public entry with no explicit accelerator argument and a stale predecessor. Then push
captured typed profile strings into the production
WorkerCommand.env vector before spawning (its fluent env builder is test-only), and
select the captured readiness duration. Generic bundled artifact verification remains 5s.
Initial startup's published queued-signal behavior stays unchanged, including mixed nodes.
No runtime production changes are authorized for cancellation. Extend the runtime fixture
activation bindings and identity-server IDs so a real native/container child pair can be held
before readiness, receive SIGTERM, then finish startup and normal deactivation in order.
Document the container pre-readiness wait separately from the unchanged shutdown tail.


## Task 4 — align harness callers and document the contract

Files: scripts/acceptance-bootstrap.py, its shell adapter and selftest,
containers/ffmpeg/worker_check.py and engine-free runner test, scripts/issue-786-copied-audio-regression.py,
CLI tests/support/real_owner_audio.py, node-agent tests/container_audio.rs, test-support
src/launcher.rs and launcher_test.rs, containers/ffmpeg/README.md and runtime_test.py as needed,
operator runbook, ADR0137 and its index row.
Interfaces: parser flags `--ffmpeg-profile`, `--ffprobe-profile` with native/container choices,
`--execution-timeout` (positive finite bounded seconds) for waited scan/compliance execute.
When omitted, default 900 only for container-selected stacks and 60 for native stacks;
explicit overrides remain independent of profile.
Verification: Mode: focused-test. Bootstrap mocked subprocess asserts admin 60, native execution 60 and container execution 900; TOML parser asserts per-worker dependency profile assignment; short-operation
wait relationships compared against runtime.OPERATION_TIMEOUT/HARNESS_COMMAND_TIMEOUT;
`just acceptance-bootstrap-selftest`, `just container-unit-check`,
`cargo test -p voom-test-support --lib launcher`.
Clock-controlled tests preserve the native single startup phase and grant container
readiness a full new phase after provisioning. Omitted startup-timeout uses 500 seconds for
provisioning and a derived container readiness phase: selected child probes, 20 seconds of
worker proofs, eight 30-second first-attempt calls (activation, heartbeat, six publications),
three 60-second CLI allowances (one in-flight snapshot and the final root/worker pair) and
one second of coordination. Both-container default is 896
seconds; preserve explicit shorter waits and native 500. A sixth publication at 502 seconds
must produce a ready receipt. A stale five-worker snapshot sampled before publication and
returned afterward must leave time for the next root/worker pair. Pin both native accelerator fixture selectors before per-case
overrides and run its diagnostic tests with container selectors in the parent.
The shell adapter keeps 510 native; an
explicit container invocation gets both maximum phases plus polling margin. Cap container
startup shutdown waits at a finite enclosing allowance: only a pre-ready container node gets
max(configured startup phase, selected child readiness plus two 10-second worker proofs
and seven 30-second first-attempt control-plane calls: heartbeat and six readiness reports) plus the
existing 45-second shutdown tail. Keep native/ready nodes and API close at 45 seconds, then
the existing forced-kill/reap path. Fake processes verify terminate/wait/escalation ordering.
Match all unambiguous profile-flag abbreviations accepted by argparse, in split and equals
forms with last-value precedence, without changing existing native option grammar. Exercise
the real shell adapter's enclosing timer without launching a stack. Cap container
startup subprocesses at the remaining phase time and reject a ready response crossing expiry;
exercise both polls and the final receipt with the controlled clock. Direct-runner tests
inspect the environment actually passed to exact Rust test executables under conflicting
ambient profiles. Smoke subprocess spy proves fixture generation stays on the native tool.
Red: parser rejects new arguments, or container execution still 60; green: commands above pass.
Implementation: emit profile fields only for a worker's present media dependencies; PCM
callers explicitly request container ffprobe and their actual FFmpeg profile, including
negative native cases. Test-support worker readiness adds margin beyond production455.
Mode: task-test-not-applicable for prose: operator/ADR explanations have no executable reader
of wording; executable contract proof comes from the tests above, no prose snapshots.
Rollback: restore native executable paths and native profiles together; remove profile TOML
fields before binary downgrade. No DB state migration or launcher policy change.

## Final verification and handoff

Run focused evidence after each task, assembled relevant suites, then required hooks. Run
fresh independent whole-branch review with frozen failure model, disposition findings, run
security review because configuration parsing and child environment boundaries change,
simplify and verify the final candidate with `just ci`. Preserve every review disposition.
Create a PR with Closes #907, drive exact-head CI green, publish required review annotation,
then report MERGE-READY without merging or deleting the worktree.
