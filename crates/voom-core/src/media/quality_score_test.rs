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
fn a_limit_is_a_measure_and_a_number() {
    let limit = |scorer: &str, measure: &str, at_least, value| {
        Ok(QualityLimit {
            scorer: scorer.to_owned(),
            measure: measure.to_owned(),
            at_least,
            value: Hundredths(value),
        })
    };
    for (text, expected) in [
        ("vmaf.average >= 93", limit("vmaf", "average", true, 9300)),
        ("banding.added<=2.5", limit("banding", "added", false, 250)),
        (
            "acme.faces.found >= -0.05",
            limit("acme.faces", "found", true, -5),
        ),
    ] {
        assert_eq!(text.parse(), expected, "{text}");
    }
    for text in [
        "vmaf.average",
        "vmaf >= 93",
        ".average >= 93",
        "vmaf. >= 93",
        "vmaf.average = 93",
        "vmaf.average >= 93 <= 95",
        "vmaf.average >= ",
        "vmaf.average >= 9.123",
        "vmaf.average >= +9",
        "vmaf.average >= 99999999999999999999",
        "vmaf.average low >= 93",
    ] {
        let error = text.parse::<QualityLimit>().unwrap_err();
        assert!(error.contains("is not a limit such as"), "{text}: {error}");
    }
}

#[test]
fn a_limit_reads_back_as_it_was_written() {
    for text in [
        "vmaf.average >= 93",
        "banding.added <= 2.5",
        "acme.faces.found >= -0.05",
        "a.b <= 0",
        "a.b >= 100",
    ] {
        let limit: QualityLimit = text.parse().unwrap();
        assert_eq!(limit.to_string(), text);
        assert_eq!(serde_json::to_value(&limit).unwrap(), json!(text));
        assert_eq!(
            serde_json::from_value::<QualityLimit>(json!(text)).unwrap(),
            limit
        );
    }
    assert!(serde_json::from_value::<QualityLimit>(json!("vmaf")).is_err());
}

#[test]
fn a_limit_must_fit_its_scorer() {
    let check = |text: &str| {
        let limit: QualityLimit = text.parse().unwrap();
        let scorer = BuiltInScorer::parse(&limit.scorer).unwrap();
        limit.check(&scorer.description())
    };
    for good in [
        "vmaf.average >= 93",
        "vmaf.worst_scenes >= 100",
        "banding.added <= -24",
        "xpsnr.average >= 0",
    ] {
        assert_eq!(check(good), Ok(()), "{good}");
    }
    for (bad, expected) in [
        (
            "vmaf.mean >= 93",
            "has no measure `mean`; it has: average, worst_scenes",
        ),
        (
            "vmaf.average <= 93",
            "`vmaf.average` needs `>=`, because a higher value is better",
        ),
        (
            "banding.added >= 2",
            "`banding.added` needs `<=`, because a lower value is better",
        ),
        (
            "vmaf.average >= 100.01",
            "is 100.01, which is not between 0 and 100",
        ),
    ] {
        let error = check(bad).unwrap_err();
        assert!(error.contains(expected), "{bad}: {error}");
    }
}

#[test]
fn the_built_in_scorers_describe_themselves_well() {
    let all: Vec<_> = BuiltInScorer::ALL
        .into_iter()
        .map(BuiltInScorer::description)
        .collect();
    assert_eq!(ScorerDescription::check_list(&all), Ok(()));
}
