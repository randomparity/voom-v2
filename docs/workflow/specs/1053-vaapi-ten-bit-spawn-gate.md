# VAAPI 10-bit spawn-time gate (#1053)

Part of #1034 (debt 0001). Consumes the recorded-format surface of #1052 / ADR 0158
without changing it. No new ADR and no migration.

## Problem

Worker selection matches a VAAPI requirement against a descriptor by encoder and
decoder name only. A device that proved only 8-bit encode (`encode_pixel_formats`
= `["nv12"]`, or the field absent on a legacy row) can therefore be assigned a
`p010` profile and fail mid-run.

## Design

All changes are in `crates/voom-control-plane/src/workflow/execution/executor/spawn.rs`.

1. **Requirement.** In `hardware_requirement`'s VAAPI arm, set
   `VaapiVideoHardwareRequirement.encode_pixel_format` to the profile's
   `pixel_format` when `voom_core::video_pixel_format_depth` reports 10 bit, else
   leave it `None` (the 8-bit baseline, ADR 0158 §4). A `main10` codec profile
   already requires a ten-bit `pixel_format` at profile validation, so an absent
   `pixel_format` is genuinely 8-bit.
2. **Match.** One helper, `vaapi_encode_format_proven(required, device)`, is true
   when the requirement names no format or the device's `encode_pixel_formats`
   contains it. It is called from both places that match a VAAPI requirement:
   `vaapi_compatibility` (live selection) and the historical-capability
   projection arm, so the two cannot disagree.
3. **Legacy descriptors.** `encode_pixel_formats` already defaults to `["nv12"]`
   on deserialize (ADR 0158 §2), so a legacy row is treated as 8-bit-only with no
   special case here.
4. **Debt.** `docs/debt/0001` status line drops the "remains the following piece"
   clause now that selection excludes unproven devices.

## Failure model

- Device proved `p010`: selected for 10-bit and 8-bit work.
- Device proved `nv12` only, or legacy row: selected for 8-bit; excluded for 10-bit.
  If no candidate remains the existing no-compatible-worker path applies; no new
  error path is added.
- Requirement without a format (every existing payload): behaviour unchanged.
- Unreadable descriptor: existing exclusion/skip behaviour unchanged.

## Tests (`spawn_test.rs`)

Proven 10-bit device selected for p010 and for 8-bit; 8-bit-only device excluded
for p010 but selected for 8-bit; legacy descriptor (field absent) excluded for
p010; requirement derivation from a 10-bit and an 8-bit profile; historical
projection agrees with live selection.

## Non-goals

Real-hardware 8/10-bit proof (maintainer step); changes to the descriptor,
requirement type or probe (#1052).
