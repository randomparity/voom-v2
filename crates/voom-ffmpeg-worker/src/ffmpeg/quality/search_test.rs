use voom_core::{OnConflict, QualityMetric, QualityTarget, encoder_descriptor};

use super::*;

const SOURCE: u64 = 1_000_000_000;

fn plan(on_conflict: OnConflict, max_size_percent: Option<u32>) -> Plan {
    plan_for("libx265", 94, on_conflict, max_size_percent)
}

fn plan_for(
    encoder: &str,
    average: u8,
    on_conflict: OnConflict,
    max_size_percent: Option<u32>,
) -> Plan {
    let target = QualityTarget {
        metric: QualityMetric::Vmaf,
        average,
        worst_scenes: Some(88),
        on_conflict,
    };
    let profile = TranscodeVideoProfile {
        encoder: encoder.to_owned(),
        max_size_percent,
        ..TranscodeVideoProfile::default_hevc()
    };
    Plan::new(
        &profile,
        target,
        encoder_descriptor(encoder).unwrap(),
        SOURCE,
    )
    .unwrap()
}

#[test]
fn the_search_never_uses_zero_with_svt_av1() {
    for (encoder, lowest) in [("libsvtav1", 1), ("libaom-av1", 0)] {
        let plan = plan_for(encoder, 94, OnConflict::KeepOriginal, None);
        let (tries, _) = HOPELESS.search(&plan);
        assert_eq!(tries.iter().map(|t| t.setting).min(), Some(lowest));
    }
}

/// A discarded encode of the whole file.
fn discarded(setting: u8, size_bytes: u64, scores: Option<QualityScores>) -> QualityEncode {
    QualityEncode {
        setting,
        written_as: String::new(),
        size_bytes,
        scores,
    }
}

/// A film whose score falls faster at higher settings and whose size halves every six settings.
struct Film {
    at_18: f64,
    percent_at_18: f64,
}

const EASY: Film = Film {
    at_18: 98.0,
    percent_at_18: 60.0,
};
const LARGE: Film = Film {
    at_18: 96.0,
    percent_at_18: 180.0,
};
const HOPELESS: Film = Film {
    at_18: 60.0,
    percent_at_18: 1.0,
};

impl Film {
    fn score(&self, setting: u8) -> f64 {
        let distance = f64::from(setting) - 18.0;
        (self.at_18 - 0.4 * distance - 0.02 * distance * distance.abs()).clamp(0.0, 100.0)
    }

    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn tried(&self, setting: u8) -> QualityTry {
        let percent = self.percent_at_18 * 2_f64.powf((18.0 - f64::from(setting)) / 6.0);
        QualityTry {
            setting,
            average: Score((self.score(setting) * 100.0) as u32),
            estimated_bytes: (percent * 10_000_000.0) as u64,
        }
    }

    fn search(&self, plan: &Plan) -> (Vec<QualityTry>, Step) {
        let mut tries = Vec::new();
        loop {
            match plan.next(&tries) {
                Step::Try(setting) => {
                    assert!(tries.iter().all(|t: &QualityTry| t.setting != setting));
                    tries.push(self.tried(setting));
                    assert!(tries.len() <= MAX_TRIES);
                }
                end => return (tries, end),
            }
        }
    }
}

fn scores(average: u32, worst_scenes: u32) -> QualityScores {
    QualityScores {
        average: Score(average),
        worst_scenes: Score(worst_scenes),
    }
}

fn encoded(setting: u8, size_bytes: u64) -> Encoded {
    Encoded {
        setting,
        size_bytes,
    }
}

#[test]
fn the_search_ends_at_the_last_setting_that_reaches_the_average() {
    for encoder in [
        "libx265",
        "hevc_nvenc",
        "libsvtav1",
        "libaom-av1",
        "hevc_vaapi",
    ] {
        for average in [60, 80, 91, 94, 96, 97] {
            let plan = plan_for(encoder, average, OnConflict::KeepOriginal, None);
            let (tries, end) = EASY.search(&plan);
            let wanted = f64::from(average);
            let Step::Encode(setting) = end else {
                unreachable!("{encoder} {average}: {end:?}");
            };
            assert!(EASY.score(setting) >= wanted, "{encoder} {average}");
            assert!(
                setting == plan.highest || EASY.score(setting + 1) < wanted,
                "{encoder} {average}: {tries:?}"
            );
            assert!(tries.len() <= 7, "{encoder} {average}: {tries:?}");
        }
    }
}

#[test]
fn a_target_out_of_reach_keeps_the_original_with_the_best_score() {
    for on_conflict in [OnConflict::KeepOriginal, OnConflict::FavorQuality] {
        let (tries, end) = HOPELESS.search(&plan(on_conflict, Some(80)));
        let Step::Keep(OriginalKeptReason::TargetOutOfReach(reason)) = end else {
            unreachable!("{end:?}");
        };
        assert_eq!(reason.wanted_average, 94);
        assert!(tries.iter().any(|t| t.average == reason.best_average));
    }
}

#[test]
fn a_file_too_large_at_its_target_follows_the_conflict_rule() {
    let (_, end) = LARGE.search(&plan(OnConflict::KeepOriginal, Some(80)));
    assert!(matches!(
        end,
        Step::Keep(OriginalKeptReason::EstimateOverSizeLimit(_))
    ));

    let (_, end) = LARGE.search(&plan(OnConflict::FavorQuality, Some(80)));
    let Step::Encode(setting) = end else {
        unreachable!("{end:?}");
    };
    assert!(LARGE.score(setting) >= 94.0);

    let (tries, end) = LARGE.search(&plan(OnConflict::FavorSize, Some(80)));
    let Step::Encode(setting) = end else {
        unreachable!("{end:?}");
    };
    let limit = SOURCE / 100 * 80;
    assert!(LARGE.tried(setting).estimated_bytes <= limit);
    assert!(
        LARGE.tried(setting - 1).estimated_bytes > limit,
        "{tries:?}"
    );
}

#[test]
fn favor_size_uses_the_best_setting_within_the_limit_when_the_target_is_out_of_reach() {
    let (_, end) = HOPELESS.search(&plan(OnConflict::FavorSize, Some(80)));
    let Step::Encode(setting) = end else {
        unreachable!("{end:?}");
    };
    assert!(HOPELESS.tried(setting).estimated_bytes <= SOURCE / 100 * 80);
    // All tried settings fit, so the best of them is used.
    assert_eq!(setting, 0);
}

#[test]
fn favor_size_keeps_the_original_when_nothing_fits() {
    let huge = Film {
        at_18: 99.0,
        percent_at_18: 100_000.0,
    };
    let (tries, end) = huge.search(&plan(OnConflict::FavorSize, Some(10)));
    let smallest = tries.iter().map(|t| t.estimated_bytes).min();
    let Step::Keep(OriginalKeptReason::EstimateOverSizeLimit(reason)) = end else {
        unreachable!("{end:?}");
    };
    assert_eq!(Some(reason.estimated_bytes), smallest);
}

#[test]
fn an_estimate_up_to_a_tenth_over_the_limit_is_encoded() {
    let plan = plan(OnConflict::KeepOriginal, Some(50));
    let tries = |bytes| {
        [
            QualityTry {
                setting: 25,
                average: Score(9400),
                estimated_bytes: bytes,
            },
            QualityTry {
                setting: 26,
                average: Score(9399),
                estimated_bytes: bytes - 1000,
            },
        ]
    };
    assert_eq!(plan.next(&tries(550_000_000)), Step::Encode(25));
    assert!(matches!(plan.next(&tries(550_000_100)), Step::Keep(_)));
}

#[test]
fn the_search_stops_after_eight_tries() {
    let plan = plan(OnConflict::KeepOriginal, None);
    let tries: Vec<QualityTry> = [10, 40, 38, 36, 34, 32, 30, 28]
        .map(|setting| QualityTry {
            setting,
            average: Score(if setting == 10 { 9900 } else { 9000 }),
            estimated_bytes: 1,
        })
        .into();
    assert_eq!(plan.next(&tries), Step::Encode(10));
    assert!(matches!(plan.next(&tries[..7]), Step::Try(_)));
}

#[test]
fn a_finished_file_over_the_limit_follows_the_conflict_rule() {
    let over = encoded(26, 520_000_000);
    let judge = |on_conflict, encoded| {
        let plan = plan(on_conflict, Some(50));
        let (tries, _) = EASY.search(&plan);
        plan.judge_size(&tries, &[], encoded)
    };
    assert!(matches!(
        judge(OnConflict::KeepOriginal, over),
        Verdict::Keep(OriginalKeptReason::OverSizeLimit(_))
    ));
    assert_eq!(judge(OnConflict::FavorQuality, over), Verdict::Accept);
    let Verdict::Again(setting) = judge(OnConflict::FavorSize, over) else {
        unreachable!("favor_size tries a smaller file");
    };
    assert!(setting > 26);
    for on_conflict in [OnConflict::KeepOriginal, OnConflict::FavorSize] {
        let exact = encoded(26, 500_000_000);
        assert_eq!(judge(on_conflict, exact), Verdict::Accept);
    }
}

#[test]
fn a_finished_file_that_misses_its_score_is_encoded_once_more() {
    for on_conflict in [OnConflict::KeepOriginal, OnConflict::FavorQuality] {
        let plan = plan(on_conflict, Some(80));
        let (tries, end) = EASY.search(&plan);
        let Step::Encode(chosen) = end else {
            unreachable!("{end:?}");
        };
        let first = encoded(chosen, 1);
        for good in [scores(9350, 8800), scores(9900, 9900)] {
            assert_eq!(plan.judge_scores(&tries, &[], first, good), Verdict::Accept);
        }
        for bad in [scores(9349, 9000), scores(9500, 8799)] {
            let Verdict::Again(setting) = plan.judge_scores(&tries, &[], first, bad) else {
                unreachable!("{bad:?}");
            };
            assert!(setting < chosen);
            // A better setting that did not change the score gives no hope for another one.
            let earlier = [discarded(chosen, 1, Some(bad))];
            assert!(matches!(
                plan.judge_scores(&tries, &earlier, encoded(setting, 1), bad),
                Verdict::Keep(OriginalKeptReason::MissedTarget(_))
            ));
        }
        // A larger miss moves the setting further, as far as the tries go.
        let tries = [18, 21, 25, 26].map(|setting| EASY.tried(setting));
        let again = |miss: u32| plan.judge_scores(&tries, &[], first, scores(9400 - miss, 9000));
        let (Verdict::Again(near), Verdict::Again(far)) = (again(60), again(300)) else {
            unreachable!("both are encoded again");
        };
        assert!(far < near, "{far} {near}");
    }
}

#[test]
fn favor_size_accepts_a_file_that_misses_its_score() {
    let plan = plan(OnConflict::FavorSize, Some(80));
    let verdict = plan.judge_scores(&[], &[], encoded(25, 1), scores(5000, 1000));
    assert_eq!(verdict, Verdict::Accept);
}

#[test]
fn there_is_no_second_encode_beyond_the_range_of_the_encoder() {
    let size_plan = plan(OnConflict::FavorSize, Some(50));
    let plan = plan(OnConflict::KeepOriginal, None);
    let tries = [EASY.tried(0)];
    assert!(matches!(
        plan.judge_scores(&tries, &[], encoded(0, 1), scores(9000, 9000)),
        Verdict::Keep(_)
    ));
    let tries = [EASY.tried(51)];
    assert!(matches!(
        size_plan.judge_size(&tries, &[], encoded(51, SOURCE)),
        Verdict::Keep(_)
    ));
}

/// All but the last are results of whole episodes that were given up after the second encode (#1442).
#[test]
fn the_third_setting_follows_from_the_first_two_encodes() {
    let plan = plan(OnConflict::KeepOriginal, Some(80));
    for (first, second, third) in [
        ((27, 9293, 8482), (26, 9374, 8665), 25),
        ((26, 9349, 8579), (25, 9419, 8729), 24),
        ((25, 9421, 8409), (23, 9558, 8765), 22),
        ((28, 9271, 8409), (27, 9364, 8566), 25),
        ((27, 9482, 8659), (26, 9548, 8797), 25),
        ((28, 9330, 8538), (27, 9408, 8693), 26),
        ((28, 9371, 8545), (27, 9454, 8730), 26),
        ((30, 9328, 8599), (29, 9414, 8756), 28),
        ((27, 9319, 8211), (26, 9398, 8424), 24),
        // Made up: only the average is too low.
        ((27, 9100, 8900), (26, 9200, 8950), 24),
    ] {
        let earlier = [discarded(
            first.0,
            400_000_000,
            Some(scores(first.1, first.2)),
        )];
        let judge = |size| {
            let second_scores = scores(second.1, second.2);
            plan.judge_scores(&[], &earlier, encoded(second.0, size), second_scores)
        };
        assert_eq!(judge(460_000_000), Verdict::Again(third));
        // The third file would be over 80 % of the source.
        assert!(matches!(
            judge(790_000_000),
            Verdict::Keep(OriginalKeptReason::MissedTarget(_))
        ));
    }
}

#[test]
fn a_setting_between_a_low_score_and_a_large_file_is_tried() {
    let plan = plan(OnConflict::KeepOriginal, Some(80));
    let low = |setting| [discarded(setting, 640_000_000, Some(scores(9465, 8688)))];
    let large = encoded(22, 835_000_000);
    assert_eq!(plan.judge_size(&[], &low(24), large), Verdict::Again(23));
    // Both ends are measured, so the setting between them may be far from the second one.
    let small = [discarded(26, 400_000_000, Some(scores(9200, 8000)))];
    let far = encoded(17, 1_400_000_000);
    assert_eq!(plan.judge_size(&[], &small, far), Verdict::Again(22));
    // Nothing lies between them.
    assert!(matches!(
        plan.judge_size(&[], &low(23), large),
        Verdict::Keep(OriginalKeptReason::OverSizeLimit(_))
    ));
}

#[test]
fn favor_size_goes_on_along_the_sizes_of_the_first_two_encodes() {
    let plan = plan(OnConflict::FavorSize, Some(50));
    let earlier = [discarded(26, 640_000_000, None)];
    let second = encoded(27, 580_000_000);
    assert_eq!(plan.judge_size(&[], &earlier, second), Verdict::Again(29));
    // The size did not change.
    assert!(matches!(
        plan.judge_size(&[], &earlier, encoded(27, 640_000_000)),
        Verdict::Keep(OriginalKeptReason::OverSizeLimit(_))
    ));
}

#[test]
fn the_third_encode_stays_near_the_second() {
    // The line through nearly equal results reaches the goal only far away.
    for on_conflict in [OnConflict::KeepOriginal, OnConflict::FavorQuality] {
        let judge = |first, second| {
            let earlier = [discarded(27, 400_000_000, Some(first))];
            plan(on_conflict, Some(80)).judge_scores(
                &[],
                &earlier,
                encoded(26, 401_000_000),
                second,
            )
        };
        for (first, second) in [
            (scores(9400, 8600), scores(9400, 8610)),
            (scores(9290, 8900), scores(9300, 8900)),
            (scores(9400, 8620), scores(9400, 8610)),
        ] {
            assert!(
                matches!(judge(first, second), Verdict::Keep(_)),
                "{second:?}"
            );
        }
        let four_steps = judge(scores(9400, 8300), scores(9400, 8400));
        assert_eq!(four_steps, Verdict::Again(22));
        let five_steps = judge(scores(9400, 8200), scores(9400, 8300));
        assert!(matches!(five_steps, Verdict::Keep(_)));
    }
    let earlier = [discarded(26, 640_000_000, None)];
    let second = encoded(27, 627_000_000);
    assert!(matches!(
        plan(OnConflict::FavorSize, Some(50)).judge_size(&[], &earlier, second),
        Verdict::Keep(_)
    ));
}

#[test]
fn favor_quality_ignores_the_size_of_the_third_encode() {
    let earlier = [discarded(27, 1_400_000_000, Some(scores(9293, 8482)))];
    let second = encoded(26, 1_600_000_000);
    let verdict = plan(OnConflict::FavorQuality, Some(80)).judge_scores(
        &[],
        &earlier,
        second,
        scores(9374, 8665),
    );
    assert_eq!(verdict, Verdict::Again(25));
}

#[test]
fn there_is_no_fourth_encode() {
    let low = scores(9300, 8700);
    let earlier = [
        discarded(27, 1, Some(scores(9100, 8500))),
        discarded(26, 1, Some(scores(9200, 8600))),
    ];
    let verdict =
        plan(OnConflict::KeepOriginal, None).judge_scores(&[], &earlier, encoded(25, 1), low);
    assert!(matches!(
        verdict,
        Verdict::Keep(OriginalKeptReason::MissedTarget(_))
    ));
    let earlier = [
        discarded(26, 800_000_000, None),
        discarded(27, 700_000_000, None),
    ];
    let verdict =
        plan(OnConflict::FavorSize, Some(50)).judge_size(&[], &earlier, encoded(28, 600_000_000));
    assert!(matches!(
        verdict,
        Verdict::Keep(OriginalKeptReason::OverSizeLimit(_))
    ));
}
