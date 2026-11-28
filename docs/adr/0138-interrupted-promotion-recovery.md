# ADR 0138: Recover interrupted terminal-artifact promotion

## Status

Accepted

## Context

Promotion can publish bytes before its address/placement transaction fails.
Source deletion before that transaction loses the existing byte-comparison proof.
ADR 0050 assigns byte work to storage-owner nodes; #528 owns migrating this
transitional promotion path. The operator explicitly approved a bounded exception
for historical recovery in [#688's scope](https://github.com/randomparity/voom-v2/issues/688#issuecomment-7234791139).

## Decision

Keep the source until the address and `placed` transaction commits. Existing
regular destinations require byte equality while the source exists. For historical
source-absent interruptions only, use the existing observer to compare destination
size and Blake3 hash with the location's durable file-version identity before
repointing. Check only the stable full-scope and legacy remaining-scope destinations,
requiring a unique identity match. Repeated pre-upgrade batch interruptions can
leave another layout outside that bounded authority; such cases fail closed with
candidate diagnostics for manual reconciliation, without additional reads or search. Absence means `NotFound`, never another I/O failure. Preserve rooted
containment, symlink rejection, no-replace publication, and transaction atomicity.

This exception adds no new byte-ownership role. Remove this control-plane
verification together with terminal promotion during #528's owner-node migration.

## Consequences

A database failure leaves the source available for retry. A crash after commit but
before best-effort source cleanup can leave an orphan in the working directory;
the durable location already points at the placed output. Historical recovery
pays a full destination read and refuses missing or mismatched identity evidence.
Derive retry layout from the full scoped set and immutable commit target paths.
Historical temp cleanup requires same-inode proof with the verified destination;
unassociated partials remain intact. Historical candidate probes create no
filesystem paths and historical adoption does not remove a reused source pathname. Source-present copies retain their reserved
namespace contract with a single-link guard before truncation.
No new durable state or schema is introduced.

## Considered & rejected

- **Adopt a destination merely because the source is absent.** judgment: a missing
  source does not establish ownership of foreign destination bytes.
- **Retain the source without historical recovery.** judgment: this prevents new
  interruptions but does not satisfy #688's already-moved recovery requirement.
- **Integrate owner-node recovery now.** judgment: lease/intent integration expands
  this bounded repair into the ownership migration explicitly assigned to #528.
