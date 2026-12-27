# Can two hashes bind a probe on mutable storage?

Issue #1330 asks whether to reduce the three full reads on a mutable SMB source.
A single counterexample to detection parity rules the candidate out regardless
of speed. This experiment makes no production decision or changes to ADRs
[0120](../../adr/0120-phase-specific-media-evidence.md) and
[0145](../../adr/0145-ext4-xfs-probe-hash-reuse.md).

## Global Constraints

Use generated local fixtures only, existing worker test dependencies, ffmpeg and ffprobe.
Keep Rust 1.95 and Linux/macOS CI support. No shares, production media, new
dependencies, production edits or publication. Fresh SMB counters are unavailable.

## Scope and approach

Add one ffprobe worker integration test harness. Model the worker read order
directly to put writes at precise boundaries without worker changes or timing
races. Measure BLAKE3 input and real ffprobe reads separately. The normalizer
stays with the worker. The hash worker, probe handler and node agent retain
their contracts and callers. No migrations or compatibility paths are needed.

The fallback opens and hashes the source, repeats the hash before ffprobe and
checks the source again after ffprobe. Compare size, digest and modification
time as in the handler and node agent together. The candidate omits only the
middle hash. Do not infer immutable capture safety from a local copy.
Neither schedule supplies a pinned source version, so capture is unsupported.

## Success

- Pair clean trials on the same generated video. Check full digests against
  original bytes, compare normalized snapshots and validate distinct clean B
  facts. Report counted hash bytes, ffprobe AVIO bytes, wall time, order and
  cache preparation. Identify historical CIFS data separately.
- Inject writes inside owner, precheck, tool and final reads. Use a controlled
  pipe for the tool write only. Include persistent replacement and an equal-size
  substitute with restored timestamp at the precheck boundary. Restore A after
  probing B, before the last hash. Check the accepted facts against B and the
  digest against A. Check live revalidation again after a later source edit.
- Exercise failed fixture staging under a private quota and abrupt ffprobe
  termination. Require no usable result, cleanup and a fresh successful retry.
- Report the outcomes and unsupported cases. Reject the candidate for mixed
  evidence, clean disagreement, missed changes or lost revalidation. The test
  should detect losing the counterexample if the modeled schedules change.

## Failure model

- **Actors and deployments** — developers and CI running locally with trusted tools.
- **Invariants and assets** — isolated writes, honest counts and no production
  binding based on experimental evidence.
- **Accepted failure classes** — host timing noise, cache residency uncertainty
  and untested interleavings preclude performance or universal safety claims.
  Both schedules can miss changes entirely between reads. An interrupted harness
  may leave bounded generated files on the test volume.
- **Covered elsewhere** — maintainers own production stability, reuse and
  publication checks. The storage operator owns live measurements and pinning.

## Threat model

- **Added boundaries** — local test directory and ffprobe subprocess output.
  No widened production boundary.
- **Actors** — the harness controls the fixture and mutations. Tool output
  may be missing or malformed.
- **Controls** — private temporary directory, fixed names, direct argv and
  generated media. Check process status, byte-count diagnostics and JSON.
  Fail the trial on unexpected errors. Publish only measurements and outcomes.
- **Out of scope** — hostile runner or toolchain and arbitrary media files.
  The experiment takes no caller-provided source.
