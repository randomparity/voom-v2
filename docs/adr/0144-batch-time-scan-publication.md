# ADR 0144 — Publish verified scan evidence when its batch is accepted

## Status

Accepted

## Context

A single-file plan can use verified facts as soon as they are durable. A missing file can only be
inferred after traversal of its root succeeds. ADR 0132 measured the difference on one corpus
and proposed moving publication. This decision adopts that proposal with an explicit rollback
floor and distinguishes file-local decisions from claims about traversal.

## Decision

The target production contract publishes an accepted batch's agreed hash and probe evidence in
the same transaction as its observations, publication mark, events and replay outcome. A rejected
batch leaves no accepted-batch or publication facts. Existing replayable errors keep their stored
responses. An exact replay returns the stored outcome. Same-address
ingest, hardlinks, sidecars and snapshot refresh retain their existing identity rules.
An evidence-less observation records presence for reconciliation and supplies no policy-ready identity.

This amends ADR 0067's clauses on provisional batches and unsuccessful scans, ADR 0077's
completion-only identity publication (also cited in ADR 0120's probe-and-plan row), and
ADR 0131's completion-only snapshot refresh. Failed,
cancelled and stale scans preserve evidence their committed batches published. Cancellation reports
that retention. Observations attest to facts at observation time. Only successful completion of the
relevant root can authorize retirement of its unobserved pre-start locations or advance its scan
pointer. A conclusion depending on several complete traversals needs successful completion for
each relevant root.

File-local plans and operations can use published evidence before completion. Preserve their
version and snapshot pins, source revalidation, owner and incarnation checks, and ticket and
lease authority. Existing catalog selectors such as `--all` and `--root` select available facts.
Events record facts. This decision adds neither a scheduling signal nor an operator mode switch.

Land the change in order. The completion-only precursor (#944) adds logical migration 0045,
physical version 8. Immutable batches carry `published_at_acceptance`, integer 0 or 1 at
insert time. The default 0 covers existing rows and precursor writes. The publication candidate
(#945) inserts 1 for the entire accepted batch, including a batch with no publishable evidence.
At success it processes evidence in unmarked batches in order before absence reconciliation.
The mark describes what happened at acceptance and remains fixed even after completion.
Owner submission cadence and small-file measurement follow in #946.

## Consequences

A partial scan can refresh part of a root. A completion conflict can delay absence reconciliation
after earlier batches have committed. To roll the candidate back on the same catalog, stop writers
and use the retained, tested precursor sharing the exact migration set. Its completion path
processes marked and unmarked batches alike. A matching location retains its identity and can
gain another snapshot. A pre-0045 binary rejects physical version 8 with `DB_SCHEMA_TOO_NEW`.
Preserve the database, its evidence and the historical pins throughout the binary switch.

## Considered & rejected

- **Keep completion-only publication in production.** Verified: ADR 0132 records first durable
  observation at 678.1 s with completion-only publication and 10.7 s with immediate submissions and
  batch publication on its local 34-file corpus. The operator approved the permanent change.
- **Update the ledger after publication.** Verified: the `scan_observation_batches_no_update`
  trigger in migration 0001 aborts updates. The transaction can commit an insert-time mark with
  the evidence it describes.
- **Downgrade to the untouched older binary.** Verified: `probe_schema` in
  `crates/voom-store/src/schema.rs` classifies an unrecognized physical version as too new.
- **Remove partial evidence or introduce a setting.** Judgment: deleting verified observations
  would invalidate historical pins. A setting would make the meaning of acceptance vary by deployment.

## Later decision (2026-12-26, #1311)

Until now one file with other bytes at a known address made its batch, and so the whole scan, fail.
Such a file is now handled in the transaction of its batch as if the old one had been deleted and a
new one put there:

- The location of the old version is retired. The old version, its jobs and its tool runs stay in the
  history.
- The new bytes become a new file asset, because nothing shows that they come from the old ones
  (`docs/specs/voom-control-plane-design.md`, "Ingest Identity Invariants"). A policy looks at it as
  at any new file. A lock on the old file does not hold for it.
- If a live record has the same inode and content, the file was moved there or is a second name. It
  keeps its file asset, as for hard links. When two files swap their names, the order of the scan
  decides which one becomes the new asset.
- A changed sidecar gets a new file asset in the bundle of its main file. The old one stays a member
  of that bundle without a location. An unchanged sidecar moves to the bundle of the new main file,
  also when that has another name, or when a main file was added and the old one is still there.
- The old record stays while an unfinished delivery uses the old file or its content, and while the
  file is being replaced or put back, or such a move is stuck (ADR 0184). The same holds for a
  converted file that has its original's place until the held original is deleted, because an undo
  still has to find it. The scan goes on, writes a warning to the log of the control plane, and a
  later scan records the new content.
- Other jobs do not hold the record. A step that reads the old file finds other bytes or no file and
  fails. A run over an input set with such a file, and each resume of it, works on the other files,
  if the policy goes on after an error. The same holds for a file that a scan found deleted. If the
  policy has no step for such a file, the run does not mention it.
- A run names each file after its path. If another file of the set was moved to that path, the old
  file gets a name with its version id. A resume keeps the names of the run before it, whatever the
  paths are now.

## Later decision (2026-12-26, #1322)

The order in which a scan finds the files no longer decides which of them keeps its file asset. A
file with the inode and content of an earlier record is that file, also when the scan first saw
other bytes at its old place and retired the location. So an old copy that was renamed to make room
for a new one keeps its file asset, and so do two files that swap their names.

This does not hold for a file that a completed scan found gone, under this name or a later one,
because that file was deleted. Nor does it hold for an original that VOOM replaced, unless it was put
back. A live record comes before a retired one, and among retired ones the last one counts. Once a
scan saw other bytes at a file's place, no later scan marks that file as gone if it was overwritten,
deleted or moved out of the library before a scan saw its new name. Its record is
therefore used again whenever the same bytes with the same inode are found. A file that VOOM wrote
has no recorded inode, so it is a new file under another name.

## Later decision (2026-12-26, #1323)

Runs work on the newest version of a file that is not retired. When a converted file was deleted or
edited, that version had no place any more, and the original could not be converted again.

- A successful scan now ends by retiring the versions that have no place and are newer than one that
  still has a place. Runs then work on that earlier version again, as after an undo (ADR 0184). It is
  the newest one that is left, so not always the original. A result in staging has a place too, also
  one of a file that failed in a later phase: runs already start from such a result, and the lost
  file was made from it. The history of the retired versions stays. This looks at all files and not only at the scanned root, so
  it also repairs files that were left like this before.
- A file of which no version has a place keeps its versions, and a run over it fails as before.
- A file that a job, a step or a delivery works on, and one with an open replacement, waits for a
  later scan. Steps that an ended job left behind do not count, because they never start. This also
  holds for replacing an original.
- A scan does not take the files in a folder that it cannot read as gone (ADR 0077, #1325). An empty
  folder where storage should be mounted can be read, so the files in it do count as gone. If
  converted files are in it, the next run converts their originals again, and a later scan records
  the files as new ones.
- A resume does not convert such a file again, because the phases that made the lost file are
  recorded as done. It leaves the file out and goes on with the other files. Its error names the first
  such file. This includes a file that the earlier run had not begun, if the version it was to start
  with is lost. A file that the earlier run had finished stays finished, also one that the policy
  blocked. If a file had been through all phases, but was not yet recorded as finished, the first
  resume names it and records it as finished, so a second one does not mention it.
