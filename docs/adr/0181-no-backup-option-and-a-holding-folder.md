# ADR 0181 — No backup option, and a holding folder that scans leave out

## Status

Accepted (2026-12-25)

## Context

ADR 0025 made `compliance execute --backup-root` copy each source before a step changed it. Since
the work moved to the storage owner's node, no run makes that copy. The option was still accepted,
and it satisfied a safety policy with `backup_required` (ADR 0028). No original was lost, because
VOOM only adds files.

The approved design for replacing originals moves them to a folder in the same storage root. A scan
reads hidden folders, so it would find them again as library files.

## Decision

1. `compliance execute` has no `--backup-root`. This replaces decision 4 of ADR 0025.
2. A safety policy with `backup_required` blocks every run that uses it. This replaces the link from
   `backup_required` to the option in ADR 0028.
3. The folder `.voom-held` at the top of a storage root belongs to VOOM. Scans leave out every folder
   with this name, in capital or small letters and at any depth, because one storage root can lie
   inside another. They do not count it as skipped.

The backup worker, `voom backup list` and the backup root of a library root stay as they are.

## Consequences

- A command that uses the option now fails with a usage error. It has made no backup since
  the work moved.
- A run with a safety policy that requires a backup cannot start until held originals count as one,
  which issue #1291 adds. To run before that, the policy has to be changed.
- If a library already has a folder with this name, the next successful scan marks its files as
  absent. The files themselves are not touched.
- Only folders below the scanned root are compared. A storage root that is itself a holding folder,
  or lies in one, is scanned.

## Considered & rejected

- **Make the option work.** judgment: it needs space for a second copy of every original, while
  moving the original to a holding folder on the same storage needs none.
- **Keep the option and refuse it with a message.** judgment: the usage error says the same, and no
  release promised the option.
- **Leave out the folder only at the top of the scanned root.** judgment: a scan of an outer storage
  root would find the held originals of an inner one.
- **Leave out all hidden folders.** judgment: a library may have media in them, and files that were
  known would be taken as deleted.
