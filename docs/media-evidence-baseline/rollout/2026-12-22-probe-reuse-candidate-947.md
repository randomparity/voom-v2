# Guarded reuse on ext4 and XFS: candidate workers (#947)

These runs check the workers that carry the [ADR 0145](../../adr/0145-ext4-xfs-probe-hash-reuse.md)
rule. The [#890 runs](README.md#ext4-and-xfs-guard-cases-890) used a spike build that admitted ext4
by its filesystem magic alone.

**Build.** `--release` workers from `fc6e9307`. SHA-256: hash worker
`56d52fccb1b02c1c3d32684ecec442c2b88b991947bc2d85be2c97ef0c0caffa`, probe worker
`56ce928af573bccbc5299b4db177fa4480f84455036424cf744206d1e9a1c4b0`.

**Setup.** A KVM guest ran the host's own kernel, 7.2.9 (Fedora 44). The filesystems were new image
files attached as virtual disks and mounted by the kernel's own drivers. No existing device was
formatted. Each 4 GiB image was made with `mkfs.ext4 -q`, `mkfs.xfs -q` or `mkfs.ext3 -q`.
`dumpe2fs` on images made the same way listed `extent` for ext4 and not for ext3.

| Cell | Format | Mounted as |
|---|---|---|
| ext4 | default ext4, e2fsprogs 1.47.3, with `extent` | `ext4`, `rw,relatime` |
| XFS | default XFS, xfsprogs 7.1.1 | `xfs`, `rw,relatime,inode64,logbufs=8,logbsize=32k,noquota` |
| ext3 format | default ext3, no `extent` | `ext4` |

The cases are the `construct` cases of the rollout instrument at `13a5d0d5` in git history, on a
generated 1,036,800,078-byte silent WAV file. Unlike the #890 runs, these did not drop the page
cache between steps. The raw records are not in the repository.

| Case | ext4 | XFS | ext3 format mounted as ext4 |
|---|---|---|---|
| unchanged | reused | reused | recomputed, no hash source |
| (a) edit before the probe, mtime restored (O1) | `pre_probe_guard` | `pre_probe_guard` | `pre_probe` |
| (b) edit during the hash read, mtime restored (O10) | `hash_drift` | `hash_drift` | `hash_drift` |
| (c) write before the probe that moves mtime | `pre_probe_guard` | `pre_probe_guard` | `pre_probe` |

Every edit was refused with `ARTIFACT_CHECKSUM_MISMATCH`. The ext3 cell shows that the mount's
filesystem name does not grant reuse: that file does not use extents, so its hash was read again.

**Invalid first attempt.** With a 276,480,078-byte file, case (b) on both ext cells was invalid: the
edit landed after the hash read had ended, so it tested nothing. The larger file fixed the
construction.

This covers one kernel and one format per filesystem. It says nothing about older kernels or speed.
