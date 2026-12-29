# ADR 0190 — Scans apply the include and exclude patterns of a root

## Status

Accepted (2026-12-28)

## Context

[ADR 0027](0027-library-root-and-scan-configuration.md) stored `include_globs` and `exclude_globs`
for a watcher that does not exist yet. A scan ignored them. A share whose root has snapshot or trash
folders could therefore not be one library root: the copies in these folders became library files.

## Decision

1. Full scans, inventories and verifications of one file apply the patterns of the root. The scan
   worker matches them while it walks, so it does not open an excluded folder.
2. `*` stands for any part of a name, `?` for one character, and `**` as a whole part of a path for
   any number of folders, also none. Every other character stands for itself. A pattern without `/`
   matches a name at any depth, another one the path from the root. Case counts.
3. Include patterns select main files. Their sidecars come with them. A sidecar of a file that is left
   out is left out too, and does not go to another file. An excluded folder is not opened, so its
   files are not known: a sidecar outside it is matched as if they did not exist. Exclude patterns win.
4. A file that the patterns leave out counts as not seen. The next successful full scan marks it as
   absent if VOOM knew it. Files on disk do not change.
5. A pattern that can match nothing, such as `/trash`, is refused when it is set. If one was stored
   before, the scan is refused with its name, because a pattern without effect would let in what the
   user wants to keep out.
6. `library root update` can remove all patterns of a kind.

The other settings that ADR 0027 stored stay without effect: depth, hidden files and symlinks.

## Consequences

- Roots that already have patterns are scanned with them from now on. Their next full scan can mark
  files as absent.
- The patterns also apply to files that VOOM made. If they leave out a converted file in the same root,
  the next full scan marks it as absent, and a later run converts the original again. The extension
  list of a root has the same effect. The help and the runbook say so.
- The scan ticket and the worker request have a new field. It is left out of the worker request when
  there are no patterns. A node agent from before this change ignores it, so update the agents too.

## Considered & rejected

- **Add the `globset` crate.** judgment: a new dependency for a matcher of about forty lines.
- **Filter in the control plane.** judgment: the worker would still read the snapshot folders, which
  can be many times larger than the library.
- **Keep known files that a pattern now leaves out.** judgment: they would stay selectable for
  conversions, though the user has just excluded them.
- **Keep files that VOOM made, whatever the patterns say.** judgment: a user who excludes a folder with
  converted files would still see them, and no scan would check that they are there.
- **Apply the setting for hidden files as well.** judgment: its default is `ignore`, so it would remove
  files from existing libraries without a choice by the user.
