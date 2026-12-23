# ADR 0156: Retain working specs for about 60 days under docs/workflow/specs

## Status

Accepted

## Context

As measured in issue #1005, `docs/` grew to 692 files and 205,068 lines, more than the production Rust code, mostly from
per-issue implementation plans and working specs. Two parallel trees held them
(`docs/superpowers/` and `docs/workflow/`). Many describe designs that later ADRs superseded,
which gives contributors and coding agents contradictory context. Git history already
preserves every removed file.

## Decision

1. Implementation plans are working notes and are not committed. `docs/workflow/plans/` is
   gitignored. The plans that were committed are removed; the few links to them now point to
   a commit permalink.
2. Working specs live only under `docs/workflow/specs/`. The legacy `docs/superpowers/` tree
   is removed and its specs are moved there. Authoritative design documents stay in
   `docs/specs/`, decisions in `docs/adr/`, and neither is subject to this retention window.
3. A working spec is retained for about 60 days after its last content change. Age is the
   most recent commit that added or modified the file; a commit that only renames it does not
   reset the clock. Once past the window a spec may be removed, because its provenance stays in
   Git history. A spec still cited as the normative source of a live ADR, debt record or runbook
   is promoted to `docs/specs/` or summarized in the citing document before it is removed.
4. `just stale-specs` lists the files past the window (`just stale-specs 90` changes it). It is
   informational and always exits 0. It is not a CI gate, so a stale spec never fails a build.
5. Removal is a separate, reviewed change. The change that adopted this policy moved the specs
   and applied no age-based deletion.

## Consequences

- Links from ADRs, runbooks and code comments use `docs/workflow/specs/` paths. A link to a
  removed file is rewritten to a commit permalink or dropped.
- Historical specs may cite scripts, recipes and plans (including never-committed `docs/superpowers/plans/` files) that no longer exist. They are
  immutable records and are not edited to hide that.
- A change that only rewrites links in a spec counts as a content change and restarts its clock.
- The 60-day figure is a policy default, not a tested constant. Change it by amending this ADR.
