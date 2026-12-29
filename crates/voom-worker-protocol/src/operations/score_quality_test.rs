use super::*;

fn measure(name: &str, min: i32, max: i32) -> MeasureDescription {
    MeasureDescription {
        name: name.to_owned(),
        better: Better::Lower,
        min,
        max,
        meaning: "how much".to_owned(),
    }
}

fn banding() -> ScorerDescription {
    ScorerDescription {
        name: "banding".to_owned(),
        version: "1".to_owned(),
        measures: vec![measure("new", 0, 24), measure("added", -24, 24)],
    }
}

fn result() -> ScoreQualityResult {
    ScoreQualityResult {
        scores: vec![ScorerResult {
            scorer: "banding".to_owned(),
            version: "1".to_owned(),
            values: [
                ("new".to_owned(), Hundredths(2400)),
                ("added".to_owned(), Hundredths(-2400)),
            ]
            .into(),
            weakest_scenes: vec![scene("new", 500)],
        }],
        not_scored: Vec::new(),
    }
}

fn scene(measure: &str, value: i64) -> WeakScene {
    WeakScene {
        measure: measure.to_owned(),
        start_ms: 0,
        length_ms: 4000,
        value: Hundredths(value),
    }
}

#[test]
fn accepts_values_at_the_ends_of_their_range() {
    let wanted = ["banding".to_owned()];
    assert_eq!(check_scores(&result(), &wanted, &[banding()]), Ok(()));
}

#[test]
fn refuses_a_result_that_differs_from_the_list() {
    type Damage = fn(&mut ScorerResult);
    let cases: [(Damage, &str); 12] = [
        (|s| s.scorer = "vmaf".to_owned(), "returned `vmaf`"),
        (|s| s.version = "2".to_owned(), "its result has version `2`"),
        (
            |s| {
                s.values.remove("new");
            },
            "`banding.new` is missing",
        ),
        (
            |s| {
                s.values.insert("old".to_owned(), Hundredths(0));
            },
            "`banding.old` is not a measure",
        ),
        (
            |s| {
                s.values.insert("new".to_owned(), Hundredths(2401));
            },
            "`banding.new` is 24.01, which is not between 0 and 24",
        ),
        (
            |s| {
                s.values.insert("added".to_owned(), Hundredths(-2401));
            },
            "is -24.01",
        ),
        (
            |s| s.weakest_scenes = vec![scene("new", 0); 21],
            "more than 20 scenes",
        ),
        (
            |s| s.weakest_scenes[0].measure = "old".to_owned(),
            "unknown measure",
        ),
        (|s| s.weakest_scenes[0].value = Hundredths(-1), "is -0.01"),
        (
            |s| s.weakest_scenes[0].length_ms = 0,
            "a scene without length",
        ),
        (
            |s| s.weakest_scenes[0].start_ms = u64::MAX,
            "impossible time",
        ),
        // A database has no larger numbers.
        (
            |s| s.weakest_scenes[0].start_ms = i64::MAX.cast_unsigned(),
            "impossible time",
        ),
    ];
    for (damage, expected) in cases {
        let mut result = result();
        damage(&mut result.scores[0]);
        let error = check_scores(&result, &["banding".to_owned()], &[banding()]).unwrap_err();
        assert!(error.contains(expected), "{expected}: {error}");
    }
}

#[test]
fn refuses_missing_repeated_and_unlisted_scorers() {
    let wanted = ["banding".to_owned()];
    let mut twice = result();
    twice.scores.push(twice.scores[0].clone());
    assert!(check_scores(&twice, &wanted, &[banding()]).is_err());
    let none = ScoreQualityResult {
        scores: Vec::new(),
        not_scored: Vec::new(),
    };
    assert!(check_scores(&none, &wanted, &[banding()]).is_err());
    let mut both = result();
    both.not_scored.push(failure("banding", "why"));
    assert!(check_scores(&both, &wanted, &[banding()]).is_err());
    let error = check_scores(&result(), &wanted, &[]).unwrap_err();
    assert!(error.contains("did not list scorer `banding`"), "{error}");
}

fn failure(scorer: &str, reason: &str) -> ScorerFailure {
    ScorerFailure {
        scorer: scorer.to_owned(),
        reason: reason.to_owned(),
    }
}

#[test]
fn a_scorer_can_fail_with_a_reason_while_another_scores() {
    let wanted = ["banding".to_owned(), "vmaf".to_owned()];
    let mut mixed = result();
    let mut check = |failed| {
        mixed.not_scored = vec![failed];
        check_scores(&mixed, &wanted, &[banding()])
    };
    assert_eq!(check(failure("vmaf", &"x".repeat(4096))), Ok(()));
    for (scorer, reason) in [
        ("vmaf", " ".to_owned()),
        ("vmaf", "x".repeat(4097)),
        ("xpsnr", "why".to_owned()),
    ] {
        assert!(
            check(failure(scorer, &reason)).is_err(),
            "{scorer} {reason}"
        );
    }
}
