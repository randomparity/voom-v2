use super::*;
use crate::encoder_caps::encoder_descriptor;

fn read(settings: &[(&str, &str)]) -> Result<QualityTarget, String> {
    QualityTarget::from_text(
        |name| {
            settings
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        },
        OnConflict::default(),
    )
}

#[test]
fn a_target_needs_an_average_and_uses_vmaf_unless_told() {
    let target = read(&[("average", "94")]).unwrap();
    assert_eq!(target.metric, QualityMetric::Vmaf);
    assert_eq!((target.average, target.worst_scenes), (94, None));
    assert_eq!(target.on_conflict, OnConflict::KeepOriginal);

    let target = read(&[
        ("metric", "xpsnr"),
        ("average", "38"),
        ("worst_scenes", "35"),
    ])
    .unwrap();
    assert_eq!(target.metric, QualityMetric::Xpsnr);
    assert_eq!((target.average, target.worst_scenes), (38, Some(35)));

    for wrong in [
        &[("metric", "vmaf")][..],
        &[("average", "0")],
        &[("average", "101")],
        &[("average", "94.5")],
        &[("average", "94"), ("worst_scenes", "95")],
        &[("average", "94"), ("worst_scenes", "0")],
        &[("average", "61"), ("metric", "xpsnr")],
        &[("average", "94"), ("metric", "psnr")],
    ] {
        assert!(read(wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_target_is_checked_against_the_other_settings() {
    let target = read(&[("average", "94")]).unwrap();
    let small = QualityTarget {
        on_conflict: OnConflict::FavorSize,
        ..target
    };
    let grain = EncoderOptions::from_pairs([("film-grain".to_owned(), "8".to_owned())]).unwrap();
    let no_grain = EncoderOptions::from_pairs([("film-grain".to_owned(), "0".to_owned())]).unwrap();
    let none = EncoderOptions::default();
    for (target, encoder, limit, tune, options, accepted) in [
        (target, "libx265", Some(100), None, &none, true),
        (target, "libx265", None, None, &none, true),
        (target, "hevc_nvenc", Some(100), Some("hq"), &none, true),
        (
            target,
            "hevc_nvenc",
            Some(100),
            Some("lossless"),
            &none,
            false,
        ),
        (target, "hevc_vaapi", Some(100), None, &none, true),
        (target, "hevc_videotoolbox", Some(100), None, &none, false),
        (target, "libsvtav1", Some(100), None, &grain, false),
        (target, "libsvtav1", Some(100), None, &no_grain, true),
        (small, "libx265", Some(80), None, &none, true),
        (small, "libx265", None, None, &none, false),
    ] {
        let descriptor = encoder_descriptor(encoder).unwrap();
        let checked = target.validate(descriptor, limit, tune, options);
        assert_eq!(
            checked.is_ok(),
            accepted,
            "{encoder} {limit:?} {tune:?}: {checked:?}"
        );
    }
}

#[test]
fn each_goal_makes_a_valid_target() {
    for (name, average, worst_scenes, limit) in [
        ("archive", 96, 92, 90),
        ("balanced", 94, 88, 80),
        ("compact", 91, 84, 70),
    ] {
        let values = QualityGoal::parse(name).unwrap().values();
        assert_eq!(
            (values.average, values.worst_scenes, values.max_size_percent),
            (average, worst_scenes, limit),
            "{name}"
        );
        let target = read(&[
            ("average", &average.to_string()),
            ("worst_scenes", &worst_scenes.to_string()),
        ])
        .unwrap();
        assert_eq!(target.metric, QualityMetric::Vmaf);
        for encoder in ["libx265", "hevc_nvenc"] {
            let descriptor = encoder_descriptor(encoder).unwrap();
            target
                .validate(descriptor, Some(limit), None, &EncoderOptions::default())
                .unwrap();
        }
    }
    let error = QualityGoal::parse("Balanced").unwrap_err();
    assert!(error.contains("archive, balanced or compact"), "{error}");
}
