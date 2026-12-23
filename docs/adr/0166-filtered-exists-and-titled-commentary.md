# ADR 0166 — Conditions can test for a matching track

## Status

Accepted (2026-12-23). Replaces the parts of
[ADR 0036](0036-authoritative-stream-condition-facts.md) that forbid a filter on `exists`.

## Context

A policy could not say "keep only English audio if there is any" (#1245). A `keep` that matches no
track fails the file, and `exists` accepted no filter. Many files also mark a commentary track only
in its title, so VOOM treated it as normal audio.

## Decision

1. `exists audio` and `exists subtitle` accept `where` with the filters that `keep` accepts. The
   compiled form already had a place for the filter, so stored policies do not change shape.
2. The filter runs to the end of the condition. Combining it with other conditions is rejected at
   upload; nested `when` blocks do that. `not exists ... where ...` is accepted and negates the
   whole test.
3. The condition is true if any track matches. If none does and a track lacks a fact the filter
   needs, the result is unknown and blocks the file.
4. A track whose title contains "commentary", in any case, counts as commentary wherever planning
   asks: filters, the role of extracted audio, and the source for compatible audio. This applies to
   files already scanned. The recorded flag stays as it is and is what conversions copy.

## Consequences

- Existing policies that use `commentary` treat titled tracks as commentary from now on.
- A title such as "No commentary" also counts.
- Audio work planned before the upgrade for a file with a titled commentary track can fail when it
  starts, because its track choice no longer matches. Planning the file again fixes it.
- A control plane older than this decision refuses to run a policy with a filtered `exists`.

## Considered & rejected

- **A separate operation for the language rule.** judgment: a condition is more general and needs no
  new job type.
- **Parentheses around the filter to allow combining.** judgment: nested `when` blocks already
  express it.
- **Recognise titles during the scan.** judgment: every file would need a rescan, and the recorded
  facts would no longer be what the file states.
