# Extraction-group abandonment command — implementation plan (#960)

Goal: expose `ControlPlane::abandon_extraction_group` as `voom artifact abandon-extraction-group`.

Architecture: one clap variant, one handler beside `recover_commit` that maps the #959 report
into a new envelope struct, and envelope tests in the existing artifact suite that build a real
stranded group. Spec: `docs/workflow/specs/2026-11-29-extraction-abandon-command-design.md`.

Tech stack: Rust, clap 4, tokio, sqlx (tests only), insta JSON snapshots.

Expected implementation size: 380–410 changed lines (S) — about 75 production lines in two CLI
files, about 295 test lines (the group fixture, its prepare-without-driver helper and state
reader) and about 35 runbook lines. Corrected after the build: the first estimate (230–290)
omitted the fixture's prepare helper and rustfmt's expansion of the handler; scope and design
are unchanged.

## Global Constraints

- One JSON envelope on stdout per invocation; exit 0 ok, 1 `BAD_ARGS`, 2 runtime error.
- No control-plane, store, ADR or migration change. Error codes come from `VoomError::code()`.
- Tests: no paused tokio time with a real pool; insta snapshots under
  `crates/voom-cli/tests/snapshots/`; review with `cargo insta review`.
- Guardrails: `cargo test -p voom-cli --test artifact_envelope abandon_extraction_group`,
  `just fmt-check`, `just lint`, `just source-checks`; `just ci` on the final candidate.

## File map

| File | Change | Owns |
|---|---|---|
| `crates/voom-cli/src/cli.rs` | modify | `ArtifactCommand::AbandonExtractionGroup` and argument bounds (S4) |
| `crates/voom-cli/src/commands/media/artifact.rs` | modify | handler and `ExtractionGroupData` envelope (S1–S3) |
| `crates/voom-cli/tests/artifact_envelope.rs` | modify | stranded-group fixture and S1–S4 proofs |
| `crates/voom-cli/tests/snapshots/artifact_envelope__*.snap` | create | two snapshot files (six envelopes) |
| `docs/runbooks/operator-node-agent.md` | modify | operator procedure (S5) |

A clean extension: no caller migrates and no path is removed.

## Task 1 — command, handler and envelope proofs

Interfaces: consumes `ControlPlane::abandon_extraction_group(&self, operation_id: u64,
expected_generation: u32) -> Result<ExtractionGroupAbandonment, VoomError>` and
`voom_control_plane::artifact::ExtractionGroupAbandonment { operation_id: u64,
dispatch_generation: u32, members: Vec<CommitArtifactReport> }`; the existing
`CommitArtifactData: From<CommitArtifactReport>`, `open_control_plane`, `emit_ok`,
`emit_voom_error`; test helpers `seed_without_commit_driver`, `create_verified_artifact`,
`artifact_tempdir`, `artifact_command`, `run`, `redact_artifact_snapshot`,
`SimulatedOwnerNode::{install_for, authorize, report_applying}`.

Verification:
- S1, S2 — Mode: focused-test. `artifact_abandon_extraction_group_releases_a_stranded_group`
  runs `NOT_FOUND` (operation 901), stale generation 1, success at generation 2 and a repeat, and
  snapshots the four envelopes; asserts both intents `aborted`, both records `failed`, operation
  `abandoned`. Red: clap rejects the unknown subcommand (exit 1, `BAD_ARGS`). Green:
  `cargo test -p voom-cli --test artifact_envelope abandon_extraction_group` passes.
- S3 — Mode: focused-test. `artifact_abandon_extraction_group_refusals_change_nothing`: one
  group whose member 1 is authorized and journaled `applying` → `CONFLICT`; one group whose
  output 1 has `commit_record_id = NULL` → `DB_UNREACHABLE`; snapshots both and asserts member
  intents, records and the operation keep their prior states. Same red and green.
- S4 — Mode: focused-test.
  `artifact_abandon_extraction_group_out_of_range_is_bad_args_before_database_open` passes
  `--operation-id 9223372036854775808` and, separately, `--dispatch-generation 4294967296`
  against a missing database file: exit 1, `BAD_ARGS`, file not created. Red: unknown
  subcommand still yields `BAD_ARGS`, so this test is green before the change; its bite is
  checked by temporarily removing the `range(..=i64::MAX…)` parser and observing exit 2.

Steps:

1. Add the three tests and the fixture to `artifact_envelope.rs`. The fixture
   `stranded_group(seeded, dir) -> StrandedGroup { intents: Vec<i64>, records: Vec<i64> }`:
   - for `member0` and `member1`: `create_verified_artifact`; spawn `cp.commit_artifact`
     (target `dir/<name>.mp4`) with no commit driver, poll `artifact_commit_intents` for the
     handle's `(id, commit_record_id, staging_location_id)`, then abort the task (the pattern of
     `artifact_abort_intent_reports_one_success_envelope_with_failed_artifact`). While member 1
     prepares, member 0's staging pin is set `retired_at = '1970-01-01T00:00:00Z'` and restored
     to `NULL` afterwards, because a standalone prepare needs one live source location (#959
     fixture);
   - insert the operation parents exactly as #959's `bind_group` does (media work, variant and
     bundle 900; worker, job, ticket and held lease 902; media snapshot 900 on the source), then
     `audio_extract_operations` row 900 (`operation_key 'abandon-group'`, state `prepared`,
     generation 2, claim lease 902, token `'group-claim'`, expiry `9999-01-01T00:00:00Z`) and one
     `audio_extract_operation_outputs` row per member (ordinal, `'audio-<n>'`, stream index n,
     `external_audio`, record target path, handle, the handle's `artifact_locations.id`,
     verification, record);
   - retire the source version (`file_versions.retired_at = '2026-11-27T00:00:00Z'`) so
     `recover-commit` cannot release the group.
2. Run the focused command; expect failure on the unknown subcommand.
3. In `cli.rs`, add after `RecoverCommit`:

```rust
    /// Abandon one stranded extraction group: abort every member intent, fail
    /// every member commit and release the operation (ADR 0139, ADR 0148).
    AbandonExtractionGroup {
        /// The `audio_extract_operations` id that names the group.
        #[arg(long, value_parser = clap::value_parser!(u64).range(..=i64::MAX.unsigned_abs()))]
        operation_id: u64,
        /// The group's current dispatch generation; any other value is refused.
        #[arg(long)]
        dispatch_generation: u32,
    },
```

4. In `artifact.rs`: import `ExtractionGroupAbandonment`; add
   `const COMMAND_ABANDON_EXTRACTION_GROUP: &str = "artifact.abandon_extraction_group";`, the
   dispatch arm, and:

```rust
#[derive(Debug, Serialize)]
struct ExtractionGroupEnvelopeData {
    extraction_group: ExtractionGroupData,
}

#[derive(Debug, Serialize)]
struct ExtractionGroupData {
    operation_id: u64,
    dispatch_generation: u32,
    members: Vec<CommitArtifactData>,
}

async fn abandon_extraction_group(
    database_url: &str,
    local: Local,
    operation_id: u64,
    dispatch_generation: u32,
) -> io::Result<i32> {
    let command = COMMAND_ABANDON_EXTRACTION_GROUP;
    let cp = match open_control_plane(command, database_url, &local).await? {
        Ok(cp) => cp,
        Err(code) => return Ok(code),
    };
    match cp.abandon_extraction_group(operation_id, dispatch_generation).await {
        Ok(group) => emit_ok(
            command,
            ExtractionGroupEnvelopeData { extraction_group: ExtractionGroupData::from(group) },
            Some(local),
            Vec::new(),
        )
        .map(|()| 0),
        Err(err) => emit_voom_error(command, &err, local),
    }
}

impl From<ExtractionGroupAbandonment> for ExtractionGroupData {
    fn from(group: ExtractionGroupAbandonment) -> Self {
        Self {
            operation_id: group.operation_id,
            dispatch_generation: group.dispatch_generation,
            members: group.members.into_iter().map(CommitArtifactData::from).collect(),
        }
    }
}
```

5. Run the focused command; accept the new snapshots with `cargo insta review` after reading
   them; rerun green. Commit `feat(cli): add artifact abandon-extraction-group command`.

## Task 2 — runbook

Verification: S5 — Mode: task-test-not-applicable. Changed surface: operator prose in
`docs/runbooks/operator-node-agent.md`; no executable consumer reads it.

Steps: add a subsection after the abandoned-drive search, stating that the command applies when
`recover-commit` on a member returns either `CONFLICT` message quoted in the spec's Problem and
no member carries a receipt, and that the owning node agent should be stopped first; giving the
read-only lookup

```sh
sqlite3 -readonly <catalog.db> "SELECT o.id, o.dispatch_generation, o.state \
  FROM audio_extract_operations o JOIN audio_extract_operation_outputs x \
  ON x.operation_id = o.id WHERE x.artifact_handle_id = <handle>;"
```

the command line, the spec's refusal table, and that a shared stale/repeat `CONFLICT` is told
apart by re-running the lookup (`abandoned` state means already done). Commit `docs(runbooks): document extraction
group abandonment`.
