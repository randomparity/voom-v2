# voom-ffmpeg-worker module split (#1022)

## Problem and authority

`ffmpeg.rs` (2,645 lines) and `handler.rs` (1,567 lines) mix argument construction,
transcode and audio execution, probing, request validation and streaming. Issue #1022
asks for cohesive submodules under ~800 lines with sibling `*_test.rs` files, public
paths kept by re-export, and no behavior change. Frozen authority: issue #1022
WORK:SCOPE token `q1022-a0c4656f`. Exclusions: none.

## Design

Pure move. No logic, argument vector, error variant, error text or error ordering
changes.

`ffmpeg/`: `args` (video codec, container and scale arguments), `video`
(`run_ffmpeg_transcode` and its input/filter arguments), `audio` (transcode,
synthesis, compatibility, extraction runners), `audio_args` (audio encoder, metadata,
lossless and AC-3/E-AC-3 admission), `audio_probe` (audio stream facts),
`audio_verify` (output-probe verification), `probe` (input/output probing),
`process` (command execution and failure classification). `ffmpeg.rs` keeps the
configuration, error and probe-fact types and re-exports every previously public item.

`handler/`: `video`, `audio`, `copy_checks` (copy preconditions), `binding`
(encoder and hardware-binding validation), `contract` (request contract and path
validation), `verify` (expected-fact checks), `stream` (progress frames and streaming).
`handler.rs` keeps the error type, dispatch, and the public handler re-exports.

Items shared across the new modules widen from private to `pub(super)` only where a
sibling needs them. Tests move beside the module they exercise; helpers used by more
than one test module live in `ffmpeg_test_support.rs` / `handler_test_support.rs`.

## Success

The crate's unit and conformance tests pass with the same test count as before the
split; `check-test-layout`, clippy and fmt are clean; `voom_ffmpeg_worker::ffmpeg::*`
and `handler::*` public paths are unchanged.
