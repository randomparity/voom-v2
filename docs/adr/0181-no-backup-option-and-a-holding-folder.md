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
2. A safety policy with `backup_required` blocks every run. This replaces the link from
   `backup_required` to the option in ADR 0028.
3. The folder `.voom-held` at the top of a storage root belongs to VOOM. Scans leave it out and do
   not count it as skipped. A folder with this name elsewhere is an ordinary folder.

The backup worker, `voom backup list` and the backup root of a library root stay as they are.

## Consequences

- A command that uses the option now fails with a usage error. It never had a backup.
- A run with a safety policy that requires a backup cannot start until held originals count as one,
  which issue #1291 adds. To run before that, the policy has to be changed.

## Considered & rejected

- **Make the option work.** judgment: it needs space for a second copy of every original, while
  moving the original to a holding folder on the same storage needs none.
- **Keep the option and refuse it with a message.** judgment: the usage error says the same, and no
  release promised the option.
- **Leave out all hidden folders.** judgment: a library may have media in them, and files that were
  known would be taken as deleted.
