# ADR 0145 — Guarded scan-probe hash reuse on native ext4 and XFS

## Status

Accepted (2026-11-29). Amends the filesystem eligibility decision in ADR 0120.

## Context

The #840 oracle detected the restored-mtime edit before the probe (O1). Its O10 case
repeated the stat comparison with an open reader. [Oracle results](../media-evidence-baseline/reuse/README.md#ext4-xfs-and-network-changetime-840)

In #890, spike-built production workers reused the unchanged fixture and detected O1
during the pre-probe check and O10 during the authoritative hash read on native ext4
and XFS. Each filesystem had one default format, one fixture and one measured Linux
7.3.3 configuration with multigrain timestamps. [Worker results](../media-evidence-baseline/rollout/README.md#ext4-and-xfs-guard-cases-890)

Workers with the rule below gave the same results on Linux 7.2.9. They recomputed the hash on an
ext3-format disk mounted as ext4.
[Candidate results](../media-evidence-baseline/rollout/2026-12-22-probe-reuse-candidate-947.md)

## Decision

With `probe_hash_reuse` enabled, a guarded scan probe may reuse on native XFS and on
positively identified native ext4 files, in addition to btrfs and tmpfs. Check the
opened regular file. XFS has distinct filesystem magic. For shared ext-family magic,
require the kernel inode's extents flag, which distinguishes an ext4 extent tree from
ext2/3 block maps. An unavailable or ambiguous identity takes the full hash path,
including an ext4 file without that flag. [Linux inode block mapping](https://docs.kernel.org/filesystems/ext4/ifork.html)

The owner-node setting still defaults off. The owner hashes the entire file. The worker
compares size, mtime, ctime and file key before and after ffprobe, and a mismatch retains
its existing error classification. Network filesystems and non-Linux platforms recompute.

## Consequences

We accept the finite construction evidence and the same-tick, forged or otherwise
preserved metadata risks in [ADR 0120](0120-phase-specific-media-evidence.md).
Older kernels and other filesystem configurations have no general detection assurance.
An operator can disable the setting and restart the node agent. Transform input and
output verification continue to use their full hashes.

## Considered & rejected

- **Keep recomputing on ext4 and XFS.** judgment: the measured configurations passed
  ADR 0120's admission checks, justifying the operator's option to avoid two full reads.
- **Admit by ext magic alone.** verified: the Linux UAPI assigns the same magic to
  ext2, ext3 and ext4. [Linux filesystem magic](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/magic.h)
- **Use the mount's filesystem name.** verified: the ext4 driver can mount a compatible
  legacy disk format. The inode extent bit supplies positive format evidence even on
  such mounts. [Linux ext4 mount implementation](https://github.com/torvalds/linux/blob/v6.12/fs/ext4/super.c)
- **Set a kernel-version threshold.** judgment: one measured configuration supplies
  insufficient evidence for a minimum version.
