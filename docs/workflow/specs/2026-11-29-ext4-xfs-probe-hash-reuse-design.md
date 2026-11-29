# Guarded scan-probe hash reuse on native ext4 and XFS

Issue #947 extends the positive file eligibility decision in the Linux ffprobe worker.
The opt-in flag, the authority of the owner hash and the existing guard failure stages
are part of [ADR 0120](../../adr/0120-phase-specific-media-evidence.md).
[ADR 0145](../../adr/0145-ext4-xfs-probe-hash-reuse.md) records the amended list.

## Global Constraints

Rust 1.95, edition 2024. Use the existing Linux-only rustix dependency and safe Rust.
Retain Linux and macOS CI coverage. Keep the node flag default off, the protocol and
durable schema unchanged, and preserve the historical #840 and #890 records.

## Eligibility

Keep the decision in `guard::on_reuse_listed_filesystem(file: impl AsFd) -> bool`.
Its existing caller owns a regular file opened without following the final symlink.
The borrowed descriptor pins the open file across both native queries. Call
`fstatfs` first. Native btrfs, tmpfs and XFS are eligible by their distinct magic.
Only the shared ext-family magic needs a second query. Call rustix's safe
`ioctl_getflags` on that same descriptor. Its retained flag bits include Linux
`FS_EXTENT_FL` (0x0008_0000) when that inode uses extent mapping. Ext2 and ext3 do
not support the extents incompatibility feature. A compatible legacy disk mounted
with the ext4 driver can still have block-mapped files. Require the positive bit.
A native ext4 inode without that bit also recomputes. This is a conservative cost
on ambiguous files. [Linux ext4 block mapping](https://docs.kernel.org/filesystems/ext4/ifork.html)
[Linux ext-family feature masks](https://github.com/torvalds/linux/blob/v6.12/fs/ext4/ext4.h)
[Linux ext4 inode flag reporting](https://github.com/torvalds/linux/blob/v6.12/fs/ext4/ioctl.c)

Failed filesystem queries, unavailable inode flags and unlisted magic follow the
existing recompute path. The decision takes at most two fixed-size kernel results.
It reads no mount tables, file contents or caller-supplied filesystem names.
Renames, bind mounts, namespace changes and detached mounts cannot retarget the
descriptor. The existing post-probe reopen and guard comparison retain their
separate purpose of detecting replacement of the request path during ffprobe.
The existing cfg gate keeps other platforms on full recomputation.

## Failure model

- Actors and deployments — owner-node operators and local writers on supported Linux
  deployments, plus the existing recompute deployment on macOS.
- Invariants and assets — the owner hash is authoritative. Reuse requires an eligible
  opened file and matching pre/post guard. A conditional ext ioctl cannot disable
  btrfs, tmpfs or XFS when flags are unavailable.
- Accepted failures — the owner can select slower full reads on an unidentified or
  block-mapped inode. Same-tick edits, privileged forgery and otherwise preserved
  metadata carry the risk accepted in ADR 0120. One configuration per filesystem in
  #840/#890 provides no general guarantee across other kernels, configurations or files.
- Covered elsewhere — transform input and output checks belong to ADR 0120.
  Deployment and rollback belong to the operator.

## Threat model

- New native input — the opened inode's kernel flags. Widened boundary — the worker
  now accepts more files for the scan probe's existing guarded result.
- Actors — the local writer controls the path and contents. The worker trusts the
  native kernel's descriptor metadata. The root operator already controls its storage.
- Controls — fixed-width filesystem magic and kernel flags from one live descriptor.
  A missing or ambiguous value rehashes. A guard difference emits only its stage.
  Filesystem names and mount prefixes in requests cannot grant reuse.
- Residual threats — deliberate kernel or privileged metadata forgery and same-tick
  changes remain within ADR 0120's accepted risk.

## Validation

Assert the positive and negative eligibility table at the guard boundary, including an
unavailable flag result and the absence of any flag query outside the ext family.
Check the actual probed inode in the adaptive guard tests since adjacent inodes may use
different block mapping. Preserve the existing tests for replacement, symlinks, pre/post
changes and default-off configuration. Keep the node runbook aligned with this policy.

Use newly built production workers and separately named generated-fixture receipts.
On default native ext4 and XFS require unchanged reuse, O1 `pre_probe_guard` and O10
`hash_drift`, both with `ARTIFACT_CHECKSUM_MISMATCH`. Exercise fallback with a real ext3-format image
mounted using the ext4 driver. Record its format and native mount type separately.
The selector table covers ext2/3-compatible flags. Capture exact kernel release,
formatter/version/features, mount options, source size and hashes of both binaries.
Record construction failures even if later diagnosed. The verdict concerns the
observed guards on these configurations. No cold-cache or timing claim follows.
