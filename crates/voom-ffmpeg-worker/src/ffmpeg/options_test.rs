use super::*;
use crate::ffmpeg::ffmpeg_test_support::profile_svtav1;

fn with_option(mut profile: TranscodeVideoProfile, name: &str) -> TranscodeVideoProfile {
    let option = (name.to_owned(), "1".to_owned());
    profile.encoder_options = EncoderOptions::from_pairs([option]).unwrap();
    profile
}

/// Encoder, option of the profile, line, and whether the line is a refusal. `FFmpeg` 8.1.3, x265 4.1 and
/// SVT-AV1 3.1.2 and 4.3.0 wrote these lines, except the title and `something new`.
const LINES: &[(&str, &str, &str, bool)] = &[
    (
        "libx265",
        "sao",
        "[libx265 @ 0x55d0] Unknown option: psy-rdo.",
        true,
    ),
    (
        "libx265",
        "sao",
        "[libx265 @ 0x55d0] Invalid value for me: 9.",
        true,
    ),
    (
        "libsvtav1",
        "scm",
        "[libsvtav1 @ 0x55d0] Error parsing option scd: 2.",
        true,
    ),
    // The title of a file is not a message of the encoder.
    (
        "libx265",
        "sao",
        "    title           : Unknown option: sao",
        false,
    ),
    (
        "libx265",
        "tskip",
        "x265 [warning]: --tskip disabled, requires --rdlevel 3 or higher",
        true,
    ),
    (
        "libx265",
        "ctu",
        "x265 [warning]: QGSize should be less than or equal to maxCUSize, setting QGSize = 32",
        false,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: halving the quality when psy-rd is enabled for 444 input. Setting \
             cbQpOffset = 6 and crQpOffset = 6",
        false,
    ),
    (
        "libx265",
        "cbqpoffs",
        "x265 [warning]: halving the quality when psy-rd is enabled for 444 input. Setting \
             cbQpOffset = 6 and crQpOffset = 6",
        true,
    ),
    (
        "libx265",
        "tu-inter-depth",
        "x265 [warning]: limit-tu disabled, requires tu-inter-depth > 1",
        false,
    ),
    (
        "libx265",
        "ref",
        "x265 [warning]: Lowering max references to 4 to meet level requirement",
        true,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: Lowering max references to 4 to meet level requirement",
        false,
    ),
    (
        "libx265",
        "ref",
        "x265 [warning]: B pyramid cannot be enabled when max references is 1, Disabling B pyramid",
        false,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: Source height < 720p; disabling lookahead-slices",
        false,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: Too few rows/columns, --wpp disabled",
        false,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: Specifying a decoder level with constant rate factor rate-control requires",
        false,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: enabling VBV with vbv-bufsize=30000kb vbv-maxrate=30000kbps. VBV \
             outputs are non-deterministic!",
        false,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: VBV underflow (-0.01)",
        false,
    ),
    (
        "libx265",
        "sao",
        "x265 [warning]: something new disabled",
        true,
    ),
    (
        "libsvtav1",
        "scm",
        "Svt[warn]: Instance 1: Restoration Filtering is unsupported with source dimensions \
             (64 / 64), disabling Restoration Filtering",
        false,
    ),
    (
        "libsvtav1",
        "scm",
        "Svt[warn]: Setting preset to M9 as it is the highest supported preset for 4k and \
             higher resolutions in Random Access mode",
        false,
    ),
    (
        "libsvtav1",
        "enable-qm",
        "Svt[warn]: Screen-content detection and tools are disabled for RA mode coding at M9 and \
             above; forcing NSC path",
        false,
    ),
    (
        "libsvtav1",
        "scm",
        "Svt[warn]: Screen-content detection and tools are disabled for RA mode coding at M9 and \
             above; forcing NSC path",
        true,
    ),
    (
        "libsvtav1",
        "scm",
        "Svt[warn]: Preset M11 is mapped to M10.",
        false,
    ),
    (
        "libsvtav1",
        "variance-boost-strength",
        "Svt[warn]: Aggressive Variance Boost strength used. This is a curve that's only useful \
             under specific situations. Use with caution!",
        false,
    ),
    (
        "libsvtav1",
        "tile-rows",
        "Svt[warn]: If you are using tiles with the intent of increasing the decoder speed, \
             please also consider using --fast-decode 1 or 2, especially if the intended decoder \
             is running with limited multi-threading capabilities.",
        false,
    ),
    (
        "libsvtav1",
        "film-grain",
        "Svt[warn]: Instance 1: It is recommended to not use Film Grain for presets greater \
             than 6 as it produces a significant compute overhead. This combination should only be \
             used for debug purposes.",
        false,
    ),
    (
        "libsvtav1",
        "enable-qm",
        "Svt[warn]: Quantization matrices will be forced off since all min/max quant matrix \
             levels are set to 15",
        true,
    ),
];

#[test]
fn a_line_is_a_refusal_only_when_it_is_about_an_option_of_the_profile() {
    for (encoder, name, line, ignored) in LINES {
        let profile = match *encoder {
            "libx265" => TranscodeVideoProfile::default_hevc(),
            _ => profile_svtav1(),
        };
        let profile = with_option(profile, name); // Progress lines end with a carriage return.
        let log = format!("frame=   10 fps=0.0\r{line}\nframe=   20 fps=0.0\r");
        let result = refuse_ignored(&profile, log.as_bytes());
        assert_eq!(result.is_err(), *ignored, "{name}: {line}");
        if let Err(error) = result {
            assert!(matches!(&error, FfmpegError::RequestRejected(text) if text.contains(line)));
        }
    }
}

/// Without options only a setting that the encoder does not know is a refusal.
#[test]
fn encoder_warnings_do_not_matter_without_options() {
    let profile = TranscodeVideoProfile::default_hevc();
    assert!(refuse_ignored(&profile, b"x265 [warning]: something new disabled\n").is_ok());
    assert!(refuse_ignored(&profile, b"[libx265 @ 0x1] Unknown option: nonsense.\n").is_err());
}
