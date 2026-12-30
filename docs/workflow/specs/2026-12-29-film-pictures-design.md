# Rebuild film pictures (#1446)

[ADR 0191](../../adr/0191-rebuild-film-pictures.md) has the decision and its reasons.

## Problem

Film that was transferred to 29.97 interlaced frames per second keeps mixed frames and uneven motion
after a conversion.

## Scope

| Part | Change |
|---|---|
| Policy, stored profile, CLI | the value `film` of `deinterlace` |
| Planner | `film` for 29.97 frames per second and 8-bit 4:2:0; skip other interlaced video |
| FFmpeg worker | film check, filters, comparison with the rebuilt original |
| Control plane | tells scorers, the finished-file check and report pictures about the film |
| Protocol 22 | `changes.deinterlace`, `film_rebuilt`, reason `not_film`, `film` in the result |

Not in scope: finding film without the setting, film stored with 25 frames per second, and originals
with more than 8 bits.

### Failure model

- Actors: an operator with local files and trusted policies; bundled and own scorers.
- At stake: originals, length and sound of the result, true quality scores.
- Accepted: videotape parts of a film lose one frame of five, because the setting is explicit and the
  check needs three quarters film. A film with little motion keeps its original.
- Covered elsewhere: replacing and undoing originals (ADR 0185).

## Success

1. A film with 29.97 frames per second gets its own pictures with 24000/1001 per second, the same
   length, and sound in step.
2. Videotape and unclear files keep their originals with the numbers of the check.
3. The interlaced mark does not decide whether a 29.97 file is looked at.
4. Scores, the finished-file check and report pictures use the rebuilt original.
5. `auto` and `off` give the same commands as before.
6. A worker without a filter names it.

## Validation

Real FFmpeg tests in `crates/voom-ffmpeg-worker/tests/film.rs` cover 1, 2, 4 and 6; planner tests cover
3; the existing tests for `auto` cover 5. Whole episodes of film, mixed and videotape material are
converted once before the change is merged.
