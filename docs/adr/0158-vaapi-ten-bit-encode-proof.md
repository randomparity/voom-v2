# ADR 0158: VAAPI 10-bit encode is probe-proven and recorded additively

## Status

Accepted. Amends [ADR 0052](0052-vaapi-device-identity-and-probe-proven-capability.md) §2.

## Context

ADR 0052 §2 makes probe-proven capability the rule for VAAPI. The startup probe encoded
only `nv12` (8-bit), yet the descriptor advertised `hevc_vaapi` with no format
qualification, so a `p010` (Main10) profile could be assigned to a device that never
encoded 10-bit (debt 0001, #1034, #1052).

`VaapiVideoAcceleratorDescriptor` and `VaapiVideoHardwareRequirement` are
`#[serde(deny_unknown_fields)]`. The descriptor is persisted in
`worker_capabilities.extra` at `$.accelerator`, so a build that predates a new key rejects
the row.

## Decision

1. **Probe.** After the 8-bit probe, startup also attempts one `hevc_vaapi` encode of
   `format=p010,hwupload` with `-profile:v main10` on the bound device. Success proves
   `p010`. Failure leaves the device usable for 8-bit, is printed on stderr naming the PCI
   address, and never refuses startup. The 8-bit probe, the decoder probes and the capacity
   probe are unchanged.
2. **Descriptor.** `VaapiVideoAcceleratorDescriptor` gains
   `encode_pixel_formats: Vec<String>`, listing the proven encode surface formats (`nv12`,
   `p010`). Absent on the wire means `["nv12"]` (`#[serde(default)]`), which is exactly
   what every row written before this ADR meant. Declaration validation requires `nv12`
   because startup always proves it.
3. **Wire compatibility.** The field is omitted from serialization when it equals
   `["nv12"]`. An 8-bit-only device therefore writes the same JSON as before and stays
   readable by older builds. Only a device that proved `p010` writes the key, and a build
   predating this ADR cannot read that row. Control plane and worker ship as one version-locked
   set (ADR 0002, ADR 0016), and a worker re-declares its descriptor on every start, so the
   exposure is a downgrade after a 10-bit-proven declaration; re-starting the worker on the
   older build rewrites the row. Upgrade the control plane before its workers: an older
   control plane rejects a 10-bit-proven descriptor outright, which costs that device all
   VAAPI use, not only 10-bit. No protocol version bump and no SQL migration are required.
4. **Requirement.** `VaapiVideoHardwareRequirement` gains
   `encode_pixel_format: Option<String>` with `#[serde(default)]`, omitted when `None`. `None`
   means the 8-bit baseline, so existing payloads are unchanged. The requirement field is
   vocabulary only; excluding a device that did not prove the named format at spawn and
   selection time is the following piece of #1034.

## Consequences

- Debt 0001's advertisement gap closes: the descriptor states which formats were proven.
- A 10-bit-capable device costs one extra probe encode at startup, inside the existing
  readiness budget.
- Real-hardware confirmation on an 8-bit-only and a 10-bit-capable driver is a maintainer
  step recorded on the PR; tests here use a scripted fake `ffmpeg`.

## Alternatives considered

- **Always emit the field.** Breaks every older reader of an 8-bit device's row for no gain.
- **Bump a protocol version.** The descriptor has no version field, and the omit-when-legacy
  rule makes one unnecessary.
- **Make 10-bit a hard startup requirement.** Refuses an otherwise usable 8-bit device.
