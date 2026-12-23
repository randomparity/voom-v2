# ADR 0161 — Failure reasons may contain local paths

## Status

Accepted (2026-12-22).

## Context

A worker's failure reason can name a path on the node that ran it, and with it a media title, a
user name or a mount name. ADR 0128 limits the length of some worker diagnostics; nothing removes
paths. The reason is stored in the ticket's failure event and, for a terminal failure, in the
failure issue VOOM opens in its own database. It is copied into CLI errors and logs. Nothing said
whether that was intended (#1190).

## Decision

1. Failure reasons may contain local paths. They are for the operator, who needs the path to find
   and fix the file.
2. They may appear where only the operator can read them: CLI output, logs, and the VOOM database
   with its events and issues. A node may also send and read back the reasons of its own work with
   its node token.
3. No route that answers without a credential may return one, and no node may be given another
   node's reasons.
4. Nothing is redacted when a reason is recorded. Whoever shares output outside the installation
   cleans it first. The operator runbook says what to look for.
5. This covers paths and names only. Credentials and tokens must never enter a reason.

## Consequences

- Anyone who can read the database, the logs or CLI output can see library paths and titles.
- A new surface with a wider audience, such as a notification or an export, must clean reasons
  itself or be decided in a new record.
- Current surfaces already follow the rule: `/health` is the only route without a credential and
  returns no reason, and the other routes require a node token and return only that node's work.

## Considered & rejected

- **Redact paths when the reason is recorded.** judgment: the stored record is the only copy, so
  the operator would lose the one detail that identifies the file.
- **Redact on output and keep the full text in the database.** judgment: the CLI is the operator's
  main view, so the detail would be missing where it is needed, and every reader would need the
  same filter.
