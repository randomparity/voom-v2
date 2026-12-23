use std::collections::BTreeMap;

use super::*;
use crate::encoder_caps::encoder_descriptor;

type Settings = &'static [(&'static str, &'static str)];

fn tuning(settings: &[(&str, &str)]) -> Result<EncoderTuning, String> {
    let settings: BTreeMap<_, _> = settings.iter().copied().collect();
    EncoderTuning::from_text(|key| settings.get(key).map(|value| (*value).to_owned()))
}

fn check(
    encoder: &str,
    preset: Option<&str>,
    tune: Option<&str>,
    settings: &[(&str, &str)],
) -> Result<(), String> {
    tuning(settings)?.validate(encoder_descriptor(encoder).unwrap(), preset, tune, None)
}

/// The table of ADR 0170.
#[test]
fn every_encoder_takes_exactly_the_settings_it_was_tested_with() {
    let settings: [(Settings, &[&str]); 10] = [
        (
            &[("lookahead_frames", "27")],
            &["libx265", "libaom-av1", "hevc_nvenc"],
        ),
        (&[("b_frames", "3")], &["libx265", "hevc_nvenc"]),
        (
            &[("keyframe_seconds", "5")],
            &["libx265", "libsvtav1", "libaom-av1", "hevc_nvenc"],
        ),
        (
            &[("maxrate_kbps", "8000"), ("bufsize_kbps", "16000")],
            &["libx265"],
        ),
        (&[("maxrate_kbps", "8000")], &["libsvtav1", "hevc_nvenc"]),
        (
            &[("adaptive_quantization", "off")],
            &["libx265", "hevc_nvenc"],
        ),
        (
            &[("adaptive_quantization", "spatial")],
            &["libx265", "hevc_nvenc"],
        ),
        (&[("adaptive_quantization", "temporal")], &["hevc_nvenc"]),
        (&[("adaptive_quantization", "both")], &["hevc_nvenc"]),
        (
            &[
                ("adaptive_quantization", "spatial"),
                ("adaptive_quantization_strength", "15"),
            ],
            &["libx265", "hevc_nvenc"],
        ),
    ];
    for encoder in [
        "libx265",
        "libsvtav1",
        "libaom-av1",
        "hevc_nvenc",
        "hevc_vaapi",
        "hevc_videotoolbox",
        "h264_videotoolbox",
    ] {
        assert_eq!(check(encoder, None, None, &[]), Ok(()), "{encoder}");
        for (settings, supported) in settings {
            let result = check(encoder, None, None, settings);
            assert_eq!(
                result.is_ok(),
                supported.contains(&encoder),
                "{encoder} {settings:?}: {result:?}"
            );
        }
    }
}

#[test]
fn values_outside_the_tested_range_are_refused() {
    for (encoder, settings, reason) in [
        (
            "libx265",
            &[("lookahead_frames", "9")][..],
            "between 10 and 250",
        ),
        (
            "libx265",
            &[("lookahead_frames", "251")],
            "between 10 and 250",
        ),
        (
            "hevc_nvenc",
            &[("lookahead_frames", "28")],
            "between 10 and 27",
        ),
        (
            "libaom-av1",
            &[("lookahead_frames", "49")],
            "between 10 and 48",
        ),
        ("libx265", &[("b_frames", "9")], "between 0 and 8"),
        ("hevc_nvenc", &[("b_frames", "5")], "between 0 and 4"),
        ("libx265", &[("keyframe_seconds", "0")], "between 1 and 60"),
        ("libx265", &[("maxrate_kbps", "8000")], "set together"),
        ("libx265", &[("bufsize_kbps", "8000")], "set together"),
        (
            "libsvtav1",
            &[("maxrate_kbps", "100001")],
            "between 100 and 100000",
        ),
        (
            "libx265",
            &[("maxrate_kbps", "1000"), ("bufsize_kbps", "10001")],
            "ten times maxrate_kbps",
        ),
        (
            "libx265",
            &[("maxrate_kbps", "1001"), ("bufsize_kbps", "500")],
            "half of maxrate_kbps",
        ),
        (
            "libx265",
            &[("adaptive_quantization_strength", "8")],
            "needs adaptive_quantization",
        ),
        (
            "hevc_nvenc",
            &[
                ("adaptive_quantization", "temporal"),
                ("adaptive_quantization_strength", "8"),
            ],
            "needs adaptive_quantization",
        ),
        (
            "libx265",
            &[
                ("adaptive_quantization", "spatial"),
                ("adaptive_quantization_strength", "16"),
            ],
            "between 1 and 15",
        ),
        ("libx265", &[("b_frames", "2.5")], "whole number"),
        ("libx265", &[("b_frames", "-1")], "whole number"),
        (
            "libx265",
            &[("adaptive_quantization", "strong")],
            "`off`, `spatial`, `temporal` or `both`",
        ),
    ] {
        let error = check(encoder, None, None, settings).unwrap_err();
        assert!(error.contains(reason), "{encoder} {settings:?}: {error}");
    }
}

#[test]
fn x265_frame_settings_that_stop_or_do_nothing_are_refused() {
    let lookahead = ("lookahead_frames", "10");
    for (preset, tune, settings, allowed) in [
        ("ultrafast", None, &[("b_frames", "4")][..], true),
        ("ultrafast", None, &[("b_frames", "5")], false),
        ("ultrafast", None, &[("b_frames", "8"), lookahead], true),
        ("superfast", None, &[("b_frames", "8")], true),
        ("medium", Some("zerolatency"), &[("b_frames", "0")], true),
        ("medium", Some("zerolatency"), &[("b_frames", "1")], false),
        (
            "medium",
            Some("zerolatency"),
            &[("b_frames", "8"), lookahead],
            false,
        ),
        ("medium", Some("zerolatency"), &[lookahead], false),
        (
            "medium",
            Some("zerolatency"),
            &[lookahead, ("maxrate_kbps", "500"), ("bufsize_kbps", "500")],
            true,
        ),
        ("fast", Some("grain"), &[lookahead], false),
        ("medium", Some("grain"), &[lookahead], true),
        (
            "medium",
            Some("grain"),
            &[lookahead, ("b_frames", "0")],
            false,
        ),
        ("medium", None, &[lookahead, ("b_frames", "0")], true),
        ("fast", Some("animation"), &[lookahead], true),
    ] {
        let result = check("libx265", Some(preset), tune, settings);
        assert_eq!(result.is_ok(), allowed, "{preset} {tune:?} {settings:?}");
    }
}

#[test]
fn nvenc_tunes_that_decide_for_themselves_refuse_the_setting() {
    let maxrate = [("maxrate_kbps", "8000")];
    for (tune, settings, allowed) in [
        ("uhq", &[("lookahead_frames", "20")][..], false),
        ("uhq", &[("b_frames", "4")], false),
        ("uhq", &[("adaptive_quantization", "off")], false),
        ("uhq", &maxrate, true),
        ("uhq", &[("keyframe_seconds", "5")], true),
        ("lossless", &maxrate, false),
        ("lossless", &[("adaptive_quantization", "both")], false),
        ("lossless", &[("adaptive_quantization", "off")], true),
        ("lossless", &[("b_frames", "0")], true),
        ("hq", &[("adaptive_quantization", "both")], true),
    ] {
        let result = check("hevc_nvenc", Some("p5"), Some(tune), settings);
        assert_eq!(result.is_ok(), allowed, "{tune} {settings:?}: {result:?}");
    }
}

#[test]
fn a_ceiling_above_the_codec_level_is_refused() {
    for (encoder, level, maxrate, bufsize, allowed) in [
        ("hevc_nvenc", "4.0", "12000", None, true),
        ("hevc_nvenc", "4.0", "12001", None, false),
        ("hevc_nvenc", "6.2", "100000", None, true),
        // libx265 uses the High tier, which NVENC does not.
        ("libx265", "4.0", "30000", Some("30000"), true),
        ("libx265", "4.0", "30001", Some("30000"), false),
        ("libx265", "4.0", "12000", Some("30001"), false),
        ("libsvtav1", "4.0", "100000", None, true),
    ] {
        let settings: Vec<_> = [("maxrate_kbps", maxrate)]
            .into_iter()
            .chain(bufsize.map(|bufsize| ("bufsize_kbps", bufsize)))
            .collect();
        let descriptor = encoder_descriptor(encoder).unwrap();
        let tuning = tuning(&settings).unwrap();
        let result = tuning.validate(descriptor, None, None, Some(level));
        assert_eq!(result.is_ok(), allowed, "{encoder} {level} {result:?}");
        assert_eq!(tuning.validate(descriptor, None, None, None), Ok(()));
    }
    // Every level that either encoder offers has a limit.
    for encoder in ["libx265", "hevc_nvenc"] {
        for level in encoder_descriptor(encoder).unwrap().codec_levels {
            assert!(hevc_level_kbps(level).is_some(), "{encoder} {level}");
        }
    }
}

#[test]
fn keyframe_distance_follows_the_frame_rate() {
    let five = tuning(&[("keyframe_seconds", "5")]).unwrap();
    for (rate, frames) in [
        ((25, 1), Some(125)),
        ((24_000, 1001), Some(120)),
        ((30_000, 1001), Some(150)),
        ((1, 60), Some(1)),
        ((25, 0), None),
        ((u64::MAX, 1), None),
    ] {
        assert_eq!(five.keyframe_frames(rate), frames, "{rate:?}");
    }
    assert_eq!(EncoderTuning::default().keyframe_frames((25, 1)), None);
}

#[test]
fn parts_and_json_name_only_what_is_set() {
    let all = tuning(&[
        ("lookahead_frames", "40"),
        ("b_frames", "0"),
        ("keyframe_seconds", "10"),
        ("maxrate_kbps", "8000"),
        ("bufsize_kbps", "16000"),
        ("adaptive_quantization", "both"),
        ("adaptive_quantization_strength", "12"),
    ])
    .unwrap();
    assert_eq!(
        all.parts().join(";"),
        "lookahead_frames=40;b_frames=0;keyframe_seconds=10;maxrate_kbps=8000;\
         bufsize_kbps=16000;adaptive_quantization=both;adaptive_quantization_strength=12"
    );
    let json = serde_json::to_string(&all).unwrap();
    assert_eq!(serde_json::from_str::<EncoderTuning>(&json).unwrap(), all);

    assert!(EncoderTuning::default().parts().is_empty());
    assert_eq!(
        serde_json::to_string(&EncoderTuning::default()).unwrap(),
        "{}"
    );
    assert!(serde_json::from_str::<EncoderTuning>(r#"{"lookahead": 5}"#).is_err());
}
