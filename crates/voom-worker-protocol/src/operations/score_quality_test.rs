use serde_json::json;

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
fn reads_the_list_of_the_design() {
    let list: Vec<ScorerDescription> = serde_json::from_value(json!([
        {"name": "banding", "version": "1", "measures": [
            {"name": "added", "better": "lower", "min": -24, "max": 24,
             "meaning": "banding in the new file less banding in the original"}]},
        {"name": "acme.faces", "version": "2.1 beta", "measures": [
            {"name": "similar", "better": "higher", "min": 0, "max": 1, "meaning": "faces"}]}
    ]))
    .unwrap();
    assert_eq!(ScorerDescription::check_list(&list), Ok(()));
}

#[test]
fn refuses_a_damaged_list() {
    type Damage = fn(&mut Vec<ScorerDescription>);
    let cases: [(Damage, &str); 12] = [
        (|l| l[0].name = "faces".to_owned(), "needs a prefix"),
        (
            |l| l[0].name = "acme.".to_owned(),
            "is not a name for a scorer",
        ),
        (
            |l| l[0].name = "Acme.x".to_owned(),
            "is not a name for a scorer",
        ),
        (
            |l| l[0].name = format!("a.{}", "x".repeat(63)),
            "is not a name",
        ),
        (|l| l.push(l[0].clone()), "`banding` is listed twice"),
        (|l| l[0].version = " ".to_owned(), "no usable version"),
        (|l| l[0].measures.clear(), "has no measures"),
        (
            |l| l[0].measures[0].name = "a.b".to_owned(),
            "not a name for a measure",
        ),
        (
            |l| l[0].measures[1].name = "new".to_owned(),
            "`banding.new` is listed twice",
        ),
        (|l| l[0].measures[0].max = 0, "has no range"),
        (
            |l| l[0].measures[0].meaning = "a\nb".to_owned(),
            "does not say what it means",
        ),
        (
            |l| l[0].measures[0].meaning = "x".repeat(9000),
            "but 8192 are allowed",
        ),
    ];
    for (damage, expected) in cases {
        let mut list = vec![banding()];
        damage(&mut list);
        let error = ScorerDescription::check_list(&list).unwrap_err();
        assert!(error.contains(expected), "{expected}: {error}");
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
    let cases: [(Damage, &str); 10] = [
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
            |s| s.weakest_scenes[0].start_ms = u64::MAX,
            "scene without length",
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
