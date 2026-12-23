# ADR 0162: NVENC takes frames from system memory

## Status

Accepted. Amends [ADR 0049](0049-accelerator-devices-are-worker-resources.md) item 8.

## Context

ADR 0049 item 8 kept frames in CUDA memory from upload or CUVID decode through `scale_cuda`
to NVENC, and took the device from the CUDA frames context instead of `-gpu`. When a video's
colour tags or size change partway through, FFmpeg rebuilds the filter graph and inserts a
software scaler. That scaler cannot take CUDA frames, so the encode fails with "Error
reinitializing filters" (#1223).

## Decision

1. Both decode modes hand NVENC system-memory frames: optional software scaling, then
   `format=<nv12|p010le>`. NVENC uploads them itself.
2. NVIDIA decode still uses CUVID on the assigned device, without
   `-hwaccel_output_format cuda`.
3. The command passes `-gpu 0`. `CUDA_VISIBLE_DEVICES` still limits the process to the
   assigned UUID, so index 0 is that device.

The rest of ADR 0049 stands, including its rule against substituting a software codec.

## Consequences

- A colour change no longer fails an NVENC encode. With NVIDIA decode, a picture that grows
  partway through still fails inside CUVID, as before.
- Scaling runs on the CPU. On a 60-second 1080p clip (RTX A6000, FFmpeg 8.1.3) encode times
  without scaling were within 3% of the CUDA-frame commands. With downscaling they ranged
  from 3% faster to 16% slower and used 4 to 6 CPU-seconds instead of about 0.4.
- Startup preflight is unchanged. It still requires `hwupload_cuda` and `scale_cuda`, which
  is stricter than these commands need.

## Considered and rejected

- **Keep CUDA frames and pass `-reinit_filter 0`.** verified: a colour change then encodes,
  but a clip whose size shrinks exits 0 with a corrupted picture (FFmpeg 8.1.3).
- **Change only software decode.** verified: the CUVID and `scale_cuda` command fails with
  the same error and exit status 218 on the same clip.
