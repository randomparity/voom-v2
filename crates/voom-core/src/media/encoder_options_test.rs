use super::*;
use crate::EncoderTuning;

fn check(
    encoder: &str,
    context: EncoderOptionContext<'_>,
    options: &[(&str, &str)],
) -> Result<(), String> {
    let options = options
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
    EncoderOptions::from_pairs(options)?.validate(encoder, context)
}

fn check_plain(encoder: &str, options: &[(&str, &str)]) -> Result<(), String> {
    check(encoder, EncoderOptionContext::default(), options)
}

const ENCODERS: [&str; 7] = [
    "libx265",
    "libsvtav1",
    "libaom-av1",
    "hevc_nvenc",
    "hevc_vaapi",
    "h264_videotoolbox",
    "hevc_videotoolbox",
];

#[test]
fn values_outside_the_tested_ones_are_refused() {
    for (name, accepted, refused) in [
        ("sao", &["0", "1"][..], &["2", "true", "", "-0", " 1"][..]),
        (
            "ref",
            &["1", "6"],
            &["0", "7", "+3", "03", "3.0", "3:csv=x"],
        ),
        (
            "cbqpoffs",
            &["-12", "0", "12"],
            &["-13", "13", "--1", "-", "-012", "-0", "00"],
        ),
        (
            "psy-rd",
            &["0", "2.0", "5.0", "0.25"],
            &[
                "5.1",
                "-1",
                "1e0",
                "inf",
                "nan",
                ".5",
                "2.",
                "2,0",
                "02.0",
                "-0.5",
                "2.0000000",
                "2.0:csv=x",
            ],
        ),
        (
            "deblock",
            &["1,-1", "-6,6"],
            &["1", "1:-1", "7,0", "1,1,1", "1, 1", ","],
        ),
        ("me", &["hex", "star"], &["hm", "HEX", "1"]),
        ("ctu", &["32", "64"], &["16", "33"]),
    ] {
        for value in accepted {
            assert_eq!(
                check_plain("libx265", &[(name, value)]),
                Ok(()),
                "{name}={value}"
            );
        }
        for value in refused {
            let error = check_plain("libx265", &[(name, value)]).unwrap_err();
            assert!(
                error.contains(&format!("`{name}` of `libx265` must be")),
                "{error}"
            );
        }
    }
}

#[test]
fn every_refusal_says_what_to_do_instead() {
    for (encoder, name, reason) in [
        (
            "libx265",
            "bframes",
            "is controlled by the setting `b_frames`",
        ),
        (
            "libx265",
            "aq-mode",
            "is controlled by the setting `adaptive_quantization`",
        ),
        (
            "libx265",
            "level-idc",
            "is controlled by the setting `codec_level`",
        ),
        (
            "libsvtav1",
            "mbr",
            "is controlled by the setting `maxrate_kbps`",
        ),
        (
            "libaom-av1",
            "cpu-used",
            "is controlled by the setting `preset`",
        ),
        (
            "hevc_nvenc",
            "rc-lookahead",
            "is controlled by the setting `lookahead_frames`",
        ),
        (
            "hevc_nvenc",
            "b",
            "is controlled by the setting `bitrate_kbps`",
        ),
        ("libx265", "csv", "reads or writes files"),
        ("libx265", "analysis-save", "reads or writes files"),
        ("libsvtav1", "fgs-table", "reads or writes files"),
        ("libaom-av1", "film-grain-table", "reads or writes files"),
        ("libx265", "psy-rd:csv", "has no encoder option"),
        ("libx265", "PSY-RD", "it has `amp`, `b-adapt`"),
        ("hevc_nvenc", "psy-rd", "it has `b_ref_mode`"),
        (
            "hevc_vaapi",
            "b_depth",
            "`hevc_vaapi` has no encoder_options",
        ),
        (
            "hevc_videotoolbox",
            "realtime",
            "`hevc_videotoolbox` has no encoder_options",
        ),
    ] {
        let error = check_plain(encoder, &[(name, "1")]).unwrap_err();
        assert!(error.contains(reason), "{encoder} {name}: {error}");
    }
}

#[test]
fn no_offered_option_reads_files_or_can_be_split_into_another_option() {
    for encoder in ENCODERS {
        for option in offered(encoder) {
            assert!(
                !FILE_OPTIONS.contains(&option.name),
                "{encoder} {}",
                option.name
            );
            assert!(
                option
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)),
                "{encoder} {}",
                option.name
            );
            for value in ["1:csv=x", "1=1", "1 1", "1\n", "1;1", "0,0:x=1", "/tmp/x"] {
                assert!(
                    !option.values.accept(value),
                    "{encoder} {} {value}",
                    option.name
                );
            }
        }
    }
}

#[test]
fn an_option_that_needs_another_is_refused_without_it() {
    let boost = ("variance-octile", "6");
    let error = check_plain("libsvtav1", &[boost]).unwrap_err();
    assert!(
        error.contains("unless `enable-variance-boost` is also set to `1`"),
        "{error}"
    );
    assert!(check_plain("libsvtav1", &[boost, ("enable-variance-boost", "0")]).is_err());
    assert_eq!(
        check_plain("libsvtav1", &[boost, ("enable-variance-boost", "1")]),
        Ok(())
    );

    let denoise = ("film-grain-denoise", "1");
    assert!(check_plain("libsvtav1", &[denoise, ("film-grain", "0")]).is_err());
    assert_eq!(
        check_plain("libsvtav1", &[denoise, ("film-grain", "8")]),
        Ok(())
    );
}

#[test]
fn an_option_that_changes_nothing_with_the_other_settings_is_refused() {
    let context = |preset, tune, tuning| EncoderOptionContext {
        preset: Some(preset),
        tune,
        tuning,
    };
    let none = EncoderTuning::default();
    let b_frames = |count| EncoderTuning {
        b_frames: Some(count),
        ..none
    };
    for (encoder, option, idle, useful) in [
        (
            "libx265",
            ("b-adapt", "2"),
            context("medium", None, b_frames(0)),
            context("medium", None, b_frames(1)),
        ),
        (
            "libx265",
            ("scenecut", "0"),
            context("medium", Some("zerolatency"), none),
            context("medium", Some("grain"), none),
        ),
        (
            "libx265",
            ("cutree", "0"),
            context("medium", Some("zerolatency"), none),
            context("medium", None, b_frames(0)),
        ),
        (
            "hevc_nvenc",
            ("b_ref_mode", "each"),
            context("p1", None, none),
            context("p1", None, b_frames(2)),
        ),
        (
            "hevc_nvenc",
            ("b_ref_mode", "each"),
            context("p5", None, b_frames(0)),
            context("p5", None, none),
        ),
        (
            "hevc_nvenc",
            ("b_ref_mode", "each"),
            context("p5", Some("ll"), none),
            context("p5", Some("hq"), none),
        ),
    ] {
        let error = check(encoder, idle, &[option]).unwrap_err();
        assert!(
            error.contains("does nothing with"),
            "{encoder} {option:?}: {error}"
        );
        assert_eq!(
            check(encoder, useful, &[option]),
            Ok(()),
            "{encoder} {option:?}"
        );
    }
}

#[test]
fn matrix_levels_are_compared_with_the_defaults_of_the_encoder() {
    let on = ("enable-qm", "1");
    for (encoder, levels, valid) in [
        ("libsvtav1", &[("qm-max", "7")][..], false),
        ("libsvtav1", &[("qm-max", "8")], true),
        ("libsvtav1", &[("qm-min", "2"), ("qm-max", "7")], true),
        ("libsvtav1", &[("qm-min", "12"), ("qm-max", "3")], false),
        ("libaom-av1", &[("qm-min", "10")], false),
        ("libaom-av1", &[("qm-min", "9")], true),
        ("libaom-av1", &[("qm-max", "4")], false),
        ("libaom-av1", &[("qm-min", "10"), ("qm-max", "12")], true),
    ] {
        let options: Vec<_> = std::iter::once(on).chain(levels.iter().copied()).collect();
        let result = check_plain(encoder, &options);
        assert_eq!(result.is_ok(), valid, "{encoder} {levels:?}: {result:?}");
    }
    // Level 15 for both would switch the matrices off.
    assert!(check_plain("libsvtav1", &[on, ("qm-min", "15")]).is_err());
}

#[test]
fn an_option_cannot_be_set_twice() {
    let error = check_plain("libx265", &[("sao", "0"), ("sao", "1")]).unwrap_err();
    assert_eq!(error, "encoder option `sao` is set twice");
}

/// Part of the durable ID of an inline profile.
#[test]
fn parts_are_sorted_by_name() {
    let options = EncoderOptions::from_pairs(
        [("sao", "0"), ("deblock", "-1,-1")].map(|(name, value)| (name.into(), value.into())),
    )
    .unwrap();
    assert_eq!(options.parts(), ["option:deblock=-1,-1", "option:sao=0"]);
    let json = serde_json::to_string(&options).unwrap();
    assert_eq!(json, r#"{"deblock":"-1,-1","sao":"0"}"#);
    assert_eq!(
        serde_json::from_str::<EncoderOptions>(&json).unwrap(),
        options
    );
}
