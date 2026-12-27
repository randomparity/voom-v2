# Keep both probe rechecks on mutable SMB sources

**No-go for #1330.** Removing the pre-probe hash saved one full logical
read but accepted the hash of one video with the dimensions of another.
Keep the three-read fallback. The experiment changes no worker, protocol,
reuse setting, scheduling or publication policy.

## The missed change

1. Hash A, a 640 × 480 video.
2. Move A aside and install valid B, 480 × 640, at the live path.
   Verify that B has A's length and modification time.
3. The fallback reopens the file and rejects the digest mismatch before
   ffprobe. The candidate omits that check and probes B.
4. Restore A before the candidate's last hash. It agrees with the first
   hash. The accepted snapshot matches the normalized clean B control,
   while the digest matches A and the restored bytes equal A.

This is a deterministic local counterexample to equal detection on a mutable
path. A change entirely between the fallback's precheck and final read could
also escape both schedules. A later live hash can detect a persistent edit
but cannot reconstruct a transient replacement after A returns.

## Paired measurements

Run the [integration tests](../../crates/voom-ffprobe-worker/tests/probe_reads.rs)
with the repository toolchain and ffmpeg and ffprobe on PATH. The second
command isolates the timing sample from the fault cases.

```sh
cargo test -p voom-ffprobe-worker --test probe_reads -- --nocapture
cargo test -p voom-ffprobe-worker --test probe_reads clean_pairs -- --nocapture
```

Measured 2026-12-27 on Linux 7.3.9, local btrfs, Rust 1.95 test profile,
ffmpeg and ffprobe 9.0.3. A is a generated four-frame raw RGB MOV at 25 fps,
3,687,121 bytes. Each timed trial starts just after writing the same bytes
to scratch. Expect warm cache. No eviction or residency measurement.
Four pairs alternated the first schedule, starting with the fallback.

| Schedule | BLAKE3 input bytes per trial | ffprobe bytes per trial | Fresh SMB counters | Wall ms in pair order |
|---|---:|---:|---|---|
| Fallback | 11,061,363 | 922,321 | unavailable | 72.05, 82.96, 73.50, 79.83 |
| Two hashes | 7,374,242 | 922,321 | unavailable | 83.86, 80.20, 79.72, 76.78 |

The timer covers the first open through the last check, including ffprobe
startup and normalization. The harness counts bytes fed to BLAKE3 and reads
ffprobe's AVIO statistics separately. The video states its bitrate, avoiding
the worker's extra packet scan. These are logical bytes. No physical I/O or
speed conclusion follows from this small warm sample.

Both schedules matched the original full BLAKE3 digest
`cfed3265cad9ddcfcee5dd092bf51bf567ca650b65d15e05fb4a8268d193c09f`
and the same worker-normalized snapshot in every clean pair. The comparison
fixes probe provenance and removes raw JSON. B's control digest was
`1561626e39c01575fde48ace1969bd2f1718416e8792d50323f1264d1724736b`.

## Fault outcomes and limits

| Injection | Fallback | Two hashes |
|---|---|---|
| Write after first MiB of owner read, change mtime | Reject at owner | Reject at owner |
| Same during precheck | Reject before probe | No such read |
| Write during tool input, restore mtime | Reject after probe | Reject after probe |
| Write during last hash, change mtime | Reject after probe | Reject after probe |
| Leave B installed | Reject before probe | Reject after probe |
| Restore A after probing B | Reject before probe | Accept mixed evidence |
| Exhaust bounded staging writer | No result | No result |
| Kill ffprobe during input | No result | No result |
| Later same-size edit with restored mtime | Fresh observation differs | Fresh observation differs |

The harness models the size, digest and timestamp agreement in the
[handler](../../crates/voom-ffprobe-worker/src/handler.rs) and
[agent](../../crates/voom-node-agent/src/scan_session.rs). It omits the
owner's extra inode and ctime checks. The replacement occurs after that read.
For tool writes and crashes only, feed a MiB through a pipe, then edit the
unread tail and count four packets or kill and reap the process. Staging
exhaustion uses a half-size memory buffer. Cleanup and clean retries succeeded
for both failure cases. These controls do not exercise disk exhaustion,
service recovery, or the worker transport. A fresh worker observation after
the later edit still rejects the old digest. Immutable capture remains
unsupported without a pinned source version and bounded private scratch.

## Historical network context

No share was accessed. In [#801's separate comparison](single-read/README.md#network-as-found-bounded-subset),
the first nonresident runs fetched 24.66 GB and 24.69 GB by host CIFS counters
for the original baseline and one-read variant. Cache hits can hide logical
rereads. Those figures do not measure this candidate. The local eligibility
evidence in [#947](rollout/2026-12-22-probe-reuse-candidate-947.md) leaves
network filesystems on the fallback under [ADR 0145](../adr/0145-ext4-xfs-probe-hash-reuse.md).
