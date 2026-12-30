# Release Process

VOOM follows the bump → tag → bump cadence so `main` always carries a `-dev`
SemVer suffix between releases. The release process is run from `main`.

## Steps

1. **Bump to the release version.** On `main`, edit the workspace
   `Cargo.toml`'s `[workspace.package] version` from `0.X.Y-dev` to `0.X.Y`.
   Run `cargo build` to refresh `Cargo.lock`, then commit:

   ```bash
   git add Cargo.toml Cargo.lock
   git commit -m "Release: 0.X.Y"
   ```

2. **Tag the release commit.**

   ```bash
   git tag -a v0.X.Y -m "voom 0.X.Y"
   git push origin v0.X.Y
   ```

   The `release.yml` workflow builds linux-x64, linux-arm64, and macos-arm64
   binaries on tag push and uploads them to a draft GitHub Release.

3. **Bump to the next dev version.** Immediately on `main`, bump
   `[workspace.package] version` from `0.X.Y` → `0.X.(Y+1)-dev` (patch) or
   `0.(X+1).0-dev` (minor). Run `cargo build`, then commit:

   ```bash
   git add Cargo.toml Cargo.lock
   git commit -m "Begin 0.X.(Y+1)-dev"
   ```

4. **Publish the GitHub Release.** Edit the draft, paste a changelog (or
   `git log v0.X.(Y-1)..v0.X.Y --oneline`), and publish. The release artifacts
   self-report version as `0.X.Y+<tag-sha>`.

   Build-script provenance smoke check (run once per release candidate): build
   the binary, commit an empty change (`git commit --allow-empty`), build
   again, run `voom version`, and confirm the reported SHA advanced.

   Dirty-flag smoke check (run once per release candidate against a debug
   build): from a clean tree, `cargo build -p voom-cli` and confirm
   `voom version` reports `dirty: false`. Edit any tracked file
   (`touch -m crates/voom-cli/src/main.rs` doesn't qualify — the file must
   actually change), rebuild, and confirm `voom version` now reports
   `dirty: true`. Debug builds re-probe via `git status --porcelain` at
   runtime so they reflect tree state regardless of build-script caching.
   Release binaries trust the compile-time flag captured by `build.rs` in CI.

## Payload compatibility (audit M4, ADR 0013)

Durable JSON payloads deny unknown fields, so cross-version reads fail loudly
rather than silently dropping a field:

- **Upgrade (binary before DB):** a new binary reading old rows tolerates absent
  optional fields (additive evolution) and rejects nothing it added.
- **Breaking change (rename/remove/retype a field):** roll the new binary out and
  do not roll it back while old-shape rows may still exist.
- **Rollback across a payload change is not transparent:** the older binary will
  intentionally reject rows the newer binary wrote. A rollback across such a
  change requires restoring the pre-upgrade database snapshot
  (see `docs/runbooks/migration-rollback.md`).

**Audio facts / protocol 5 (ADR 0114).** Optional lossless settings and observed
sample rate/format/precision are additive: old settings/result JSON remains
readable. Persisted `media_dispatch.schema` is separately exact and advances
from 4 to 5 with the worker protocol. Before swapping binaries, quiesce workflow
ticket creation and complete unfinished schema-4 media work, or explicitly
operator-disposition it using the byte-touching drain procedure below. The
stored envelope set includes probe, transcode audio/video, extract audio, remux,
backup and artifact verification; none accepts a schema-4 execution envelope in
protocol 5. Quiesce writers before the drain so they cannot replenish old work.
This note authorizes no operational drain or database deletion by itself.
Deploy the coordinated control-plane/node-agent/worker binaries before new
settings/facts are written. Rollback after new writes requires restoring the
pre-upgrade database snapshot. FLAC/ALAC/PCM encoding targets remain unimplemented
by this prerequisite; see issues #761–#763.

**Probe hash reuse / protocol 6 (ADR 0120).** The hash result's `changed_at_ns`, the probe
request's `guard`, the probe result's `hash_source` and the scan evidence's `hash_source` are
optional and omitted when unused, so old result and evidence JSON remains readable.
Persisted `media_dispatch.schema` advances from 5 to 6 with the worker protocol: drain or
operator-disposition unfinished schema-5 media work exactly as for protocol 5 above. Upgrade
the control plane, every node agent and every bundled worker together with
`probe_hash_reuse` off, and turn it on only after the whole fleet runs protocol 6; a
protocol-5 control plane rejects reused evidence at the scan-batch decode. A control plane and
node agent built with ADR 0123 refuse each other at activation, before any lease, unless both
are on the same protocol version and include ADR 0123. The rollback is
the setting. Rows written with recomputed hashes stay byte-identical, but a fleet-wide binary
downgrade still needs the same drain or operator disposition of unfinished schema-6 media work,
because a protocol-5 binary rejects every schema-6 envelope; once reused evidence rows exist it
needs the pre-upgrade database snapshot instead.

**Worker configuration failure class (ADR 0160).** `worker_config_invalid` and
`WORKER_CONFIG_INVALID` are new persisted values under protocol 6, so the protocol version check
does not catch a mix of builds with and without them. Replace the control plane first, then the
node agents and bundled workers together. An older control plane cannot read a failure report
that carries the class: the report is lost and the work is retried when its lease expires.
The rejection also stops the node agent that sent it, which ends its other leases; restart that
agent after the control plane is replaced.
Rolling the control plane back after such a failure was recorded needs the pre-upgrade database
snapshot.

**Tool-run records / protocol 7 (ADR 0167).** Persisted `media_dispatch.schema` advances from 6 to 7
with the worker protocol, so let running jobs finish, then drain or operator-disposition
unfinished schema-6 media work exactly as for protocol 5 above. Upgrade the control plane, every
node agent and every bundled worker together. Migration 0051 only adds the `tool_runs` table. An
older binary refuses the migrated database with `DB_SCHEMA_TOO_NEW`, so rolling back needs the
pre-upgrade database snapshot. Files made before the upgrade have no recorded command.

**Decisions and conversion tags / protocol 8 (ADR 0168).** Persisted `media_dispatch.schema` advances
from 7 to 8 with the worker protocol, so let running jobs finish, then drain or operator-disposition
unfinished schema-7 media work exactly as for protocol 5 above. Upgrade the control plane, every
node agent and every bundled worker together. Migration 0052 only adds the `policy_decisions` table,
a column on `jobs` and an index. An older binary refuses the migrated database with
`DB_SCHEMA_TOO_NEW`, so rolling back needs the pre-upgrade database snapshot. Files made before the
upgrade have no recorded decisions and no tag.

**Deinterlacing / protocol 9 (ADR 0169).** Persisted `media_dispatch.schema` advances from 8 to 9 with
the worker protocol, so let running jobs finish, then drain or operator-disposition unfinished
schema-8 media work exactly as for protocol 5 above. Upgrade the control plane, every node agent and
every bundled worker together. Migration 0053 only adds a column to `video_profiles`; existing
profiles do not deinterlace. An older binary refuses the migrated database with
`DB_SCHEMA_TOO_NEW`, so rolling back needs the pre-upgrade database snapshot.

**Encoder settings / protocol 10 (ADR 0170).** Persisted `media_dispatch.schema` advances from 9 to
10 with the worker protocol, so let running jobs finish, then drain or operator-disposition
unfinished schema-9 media work exactly as for protocol 5 above. Upgrade the control plane, every node
agent and every bundled worker together. Migration 0054 only adds a column to `video_profiles`;
existing profiles set none of the new settings. An older binary refuses the migrated database with
`DB_SCHEMA_TOO_NEW`, so rolling back needs the pre-upgrade database snapshot.

**Encoder options / protocol 11 (ADR 0171).** Persisted `media_dispatch.schema` advances from 10 to
11 with the worker protocol, so let running jobs finish, then drain or operator-disposition
unfinished schema-10 media work exactly as for protocol 5 above. Upgrade the control plane, every
node agent and every bundled worker together. Migration 0055 only adds a column to `video_profiles`;
existing profiles have no options. An older binary refuses the migrated database with
`DB_SCHEMA_TOO_NEW`, so rolling back needs the pre-upgrade database snapshot.

**Kept originals / protocol 12 (ADR 0174).** Persisted `media_dispatch.schema` advances from 11 to
12 with the worker protocol, so let running jobs finish, then drain or operator-disposition
unfinished schema-11 media work exactly as for protocol 5 above. Upgrade the control plane, every
node agent and every bundled worker together. Migration 0056 only adds the empty table
`kept_originals`. An older binary refuses the migrated database with `DB_SCHEMA_TOO_NEW`, so rolling
back needs the pre-upgrade database snapshot.

**Size limit / protocol 13 (ADR 0175).** Persisted `media_dispatch.schema` advances from 12 to 13
with the worker protocol, so let running jobs finish, then drain or operator-disposition unfinished
schema-12 media work exactly as for protocol 5 above. Upgrade the control plane, every node agent and
every bundled worker together. There is no database migration.

**Quality targets / protocol 14 (ADR 0176).** Persisted `media_dispatch.schema` advances from 13 to
14 with the worker protocol, so let running jobs finish, then drain or operator-disposition
unfinished schema-13 media work exactly as for protocol 5 above. Upgrade the control plane, every
node agent and every bundled worker together. There is no database migration. A worker now also runs
short scoring tests when it starts.

**Replaced originals / protocols 15 to 17 (ADR 0183, ADR 0184, ADR 0185).** Persisted
`media_dispatch.schema` advances from 14 to 17 with the worker protocol, so let running jobs finish,
then drain or operator-disposition unfinished media work of older schemas exactly as for protocol 5
above. Upgrade the control plane, every node agent and every bundled worker together. Migration 0057
adds the empty table `original_swaps` and a column to `library_roots`; no library root allows
replacing originals after the upgrade. Migration 0058 rebuilds `original_swaps` with its rows and adds
the empty table `storage_space`. An older binary refuses the migrated database with
`DB_SCHEMA_TOO_NEW`, so rolling back needs the pre-upgrade database snapshot. Before you roll back,
put every held original back with `voom original undo`: an older binary does not know where it is. A
deleted original cannot be put back.

**Quality scorers / protocol 19 (ADR 0189).** Persisted `media_dispatch.schema` advances to 19 with
the worker protocol, so let running jobs finish, then drain or operator-disposition unfinished media
work of older schemas exactly as for protocol 5 above. Upgrade the control plane, every node agent and
every bundled worker together. Migration 0061 adds the empty tables `quality_checks` and
`quality_check_scorers`. An older binary refuses the migrated database with `DB_SCHEMA_TOO_NEW`, so
rolling back needs the pre-upgrade database snapshot. Scoring needs `score_quality` in the operations
of a worker; an older agent refuses that configuration.

**Minimum quality / protocol 20 (ADR 0189).** Persisted `media_dispatch.schema` advances from 19 to 20
with the worker protocol, so let running jobs finish, then drain or operator-disposition unfinished
media work of older schemas exactly as for protocol 5 above. Upgrade the control plane, every node
agent and every bundled worker together. Quality scorers that you added must use protocol 20 as well;
until then the agent goes on without them. Migration 0062 adds columns to `quality_checks` and
`quality_check_scorers` and the empty table `quality_decisions`, and rebuilds `issues` with its rows.
Existing checks have no verdict. An older binary refuses the migrated database with
`DB_SCHEMA_TOO_NEW`, so rolling back needs the pre-upgrade database snapshot.

**Quality report / protocol 21 (ADR 0189).** Persisted `media_dispatch.schema` advances from 20 to 21
with the worker protocol, so let running jobs finish, then drain or operator-disposition unfinished
media work of older schemas exactly as for protocol 5 above. Upgrade the control plane, every node
agent and every bundled worker together. Quality scorers that you added must use protocol 21 as well;
until then the agent goes on without them. There is no migration. The pictures of a report need
`take_pictures` in the operations of the FFmpeg worker; an older agent refuses that configuration.

**Pictures of a film / protocol 22 (ADR 0191).** Persisted `media_dispatch.schema` advances from 21 to
22 with the worker protocol, so let running jobs finish, then drain or operator-disposition unfinished
media work of older schemas exactly as for protocol 5 above. Upgrade the control plane, every node
agent and every bundled worker together. Quality scorers that you added must use protocol 22 as well:
`changes.deinterlaced` is now `changes.deinterlace`, with `off`, `auto` or `film`. Until then the agent
goes on without them. Migration 0063 lets a stored video profile have `deinterlace` `film`; existing
profiles keep their value. An older binary refuses the migrated database with `DB_SCHEMA_TOO_NEW`, so
rolling back needs the pre-upgrade database snapshot.

**Inventory groups / protocol 23 (ADR 0188).** Stored `media_dispatch.schema` advances
from 22 to 23. Before upgrading or downgrading, stop ticket creation and drain
unfinished media work or resolve it explicitly as described for protocol 5.
Finish or cancel active inventories. Upgrade the CLI, API, agents, bundled workers
and custom quality scorers together. This change uses migration 0060 and adds no
migration. Back up the database before upgrading. Restore that backup to return
to a writer that cannot maintain inventory membership.

**Direct verification / protocol 24 (ADR 0188).** Stored `media_dispatch.schema`
advances from 23 to 24. Before changing versions, stop ticket creation, finish
or cancel scans including inventory and verification, and drain or explicitly
resolve unfinished media work as described for protocol 5. Back up SQLite.
Upgrade the CLI, API, agents, bundled workers and custom quality scorers together.
Apply migration 0066 (physical 26) with `voom init` before restarting services.
Earlier sessions have no verification binding. Re-inventory legacy roots before
selecting an entry. To roll back, restore the pre-upgrade backup and matching
binaries. Earlier binaries reject the migrated database with `DB_SCHEMA_TOO_NEW`.

`tickets.payload` carries a breaking change under this contract (ADR 0069): a
byte-touching workflow ticket now requires a `declared_artifact_access` declaration, and a
row written before that binary no longer decodes. No backfill is possible — the
declaration names a storage root and location the old row never recorded.

**Upgrade.** Quiesce workflow ticket creation, then fail or delete every unfinished
workflow ticket whose kind names a byte-touching operation, then roll the new binary
out. No shipped command does either half yet — `voom ticket` offers only `list` and
`show`, and `voom job cancel` takes non-byte-touching tickets with the job — so both
steps currently require direct SQL against `tickets`. Issue #480 tracks shipping the
control. Quiescing first is load-bearing: the binary performing the drain is the one still
rendering old-shape tickets, so draining against a live writer leaves everything
rendered between the drain and the swap undecodable. A ticket rendered against
node-owned roots (ADR 0055) references a live rooted location and dispatches normally
today, so skipping the step loses completable work rather than delaying it.

**Which kinds.** Fifteen operations are byte-touching (`OperationKind::is_byte_touching`).
The drain predicate is every one of them under the workflow namespace:

```sql
WHERE state NOT IN ('succeeded', 'failed', 'cancelled')
  AND kind IN (
    'synthetic.workflow.operation.scan_library',
    'synthetic.workflow.operation.probe_file',
    'synthetic.workflow.operation.hash_file',
    'synthetic.workflow.operation.back_up_file',
    'synthetic.workflow.operation.remux',
    'synthetic.workflow.operation.transcode_video',
    'synthetic.workflow.operation.transcode_audio',
    'synthetic.workflow.operation.edit_tracks',
    'synthetic.workflow.operation.extract_audio',
    'synthetic.workflow.operation.verify_artifact',
    'synthetic.workflow.operation.check_finished_file',
    'synthetic.workflow.operation.score_quality',
    'synthetic.workflow.operation.take_pictures',
    'synthetic.workflow.operation.commit_artifact',
    'synthetic.workflow.operation.delete_artifact'
  )
```

Confirm the list against `is_byte_touching` before running it — nothing enforces the
agreement, and issue #512 tracks a guardrail that would. **The seven-operation list further
down, under the rights-table procedure, is the #484 output-producing set and is not the
drain set.** Draining only those seven leaves `scan_library`, `probe_file`, `hash_file`,
`verify_artifact`, and `delete_artifact` behind; `verify_artifact` has a production
producer today, so that is not a theoretical omission.

**What skipping the drain actually looks like.** When the dispatch loop polls an
undrained byte-touching ticket, it fails that ticket alone, without a lease
(`executor/spawn.rs`, ADR 0149). The ticket gets a `malformed_ticket_payload`
`terminal_failure` issue (ADR 0018) naming the ticket and the decode error. Well-formed
tickets in the same workflow keep running under the run's failure mode. Under an `Abort`
error strategy the job still fails once in-flight work drains.

The undrained ticket's own work is lost, as are the expansion children it would have
produced. Treat the drain as required rather than advisable, and size the window so that
no ticket is missed. Fold the drain into the ADR 0055 flag-day root-assignment and rescan
procedure, which such a deployment already owes.

The same drain covers a second break in the same release, and must be stated to,
because the two have different symptoms. Ticket-kind normalization became strict
(ADR 0069): a kind of the form `synthetic.workflow.operation.<suffix>` whose suffix
is not a known operation is now rejected at lease acquisition, so such a ticket is
permanently unleasable rather than merely undecodable. Drain those alongside the
byte-touching ones.

Two capacity effects follow for such a kind, and they are not the same one.

- **Audit `worker_grants` keys.** `max_parallel` is looked up by the kind as stored, so a
  grant entry keyed on the bare `<suffix>` no longer matches. That worker falls back to
  its `*` limit, or to 1 when it has none — which can raise *or* lower its effective
  limit depending on the grant. This holds on every deployment carrying such a grant.
- **A held lease usually still counts.** Capacity computed under the same namespaced kind
  binds that kind on both sides and counts the lease. It goes uncounted only where a
  separate custom-local ticket kind exactly equal to the suffix also exists, so that
  capacity is computed for the bare token; that worker can then be over-subscribed until
  the leases drain or expire. Check whether any such kind exists before watching for it.

All of these end once the drain completes, and none can recur afterwards, since no
renderer emits an unknown suffix.

**This drain is the standing procedure for any change to the rights table, not a
one-off for this release.** `validate_artifact_access` compares a stored declaration
against the whole entry list `declaration_for` computes from the operation→rights
mapping compiled into the binary reading it, and the payload carries no version
marker. So editing that mapping invalidates every in-flight persisted ticket for the
affected operations, with the same symptom as above: an undecodable row, no possible
backfill, and a drain required.

The release that closes #484 makes that edit (ADR 0147). The change covers the seven
output-producing operations: `remux`, `transcode_video`, `transcode_audio`,
`extract_audio`, `edit_tracks`, `back_up_file`, and `commit_artifact`. Their `write`
entry moves from the source root to the root the ticket writes into, which is staging, or
the backup root for `back_up_file`. Their rendered payload also gains a required
`rendered_payload.destination_storage_root_id`. Every such ticket written by an earlier
release lacks that key, so the new binary cannot decode it. The row never recorded the
destination, so no backfill is possible. Quiesce and drain those seven operations before
the swap. The drain is mandatory rather than advisable, and an undrained row is not
limited to its own lost work:
- The executor fails the row alone, and its work and expansion children are lost.
- Remote acquisition fails every acquire that reaches an undrained ticket of a
  node-local-dispatch kind.
- Owner-local admission lets an undrained `edit_tracks` or `commit_artifact` ticket
  through without the owner check.

The alternative — a declaration schema version plus a reader tolerant of older
mappings — is deliberately not taken. It is more machinery than the risk warrants and
would re-introduce the second accepted wire format that issue #475's sixth acceptance
criterion forbids. The cost is paid at deployment instead, which is why it is written
down here.

**Rollback.** Restoring the pre-upgrade snapshot, as the general rule above says, is
always safe and reverts everything. This change also permits a narrower option, because
its new shape is confined to `tickets.payload` for every production row: quiesce, then fail or delete the byte-touching
tickets the new binary wrote, before the older binary reads them. That preserves every
other row the new binary committed, at the cost of leaving those tickets' workflows
incomplete. Take the snapshot if you want a clean revert of all of it.

`policy_versions.compiled_json` follows this contract. Existing compiled policy
versions remain readable by a newer binary, including documented legacy wire
forms. Add a field only as optional/defaulted, deploy the reader before any
writer can persist it, and take the pre-upgrade snapshot before that write path
is enabled. If rollback is required after the newer field has been written,
restore that snapshot; an older binary must reject the newer row rather than
silently reinterpret the policy.

## Never

- Amend tags after creation.
- Force-push to `main`.
- Skip the post-release bump commit (otherwise the next `main` build reports
  the released version, breaking `--release` provenance).
