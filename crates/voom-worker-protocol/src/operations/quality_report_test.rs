use super::*;

#[test]
fn a_score_is_written_with_two_decimals() {
    for (score, text) in [(9405, "94.05"), (10000, "100.00"), (7, "0.07")] {
        assert_eq!(Score(score).to_string(), text);
    }
}

#[test]
fn a_summary_names_each_try_and_each_encode() {
    let encode = |setting, size_bytes, scores| QualityEncode {
        setting,
        written_as: "voom-quality-a/encode-1.mkv".to_owned(),
        size_bytes,
        scores,
    };
    let report = QualityReport {
        setting_name: "cq".to_owned(),
        model: None,
        samples: None,
        tries: [(28, 9500), (30, 9360)]
            .map(|(setting, average)| QualityTry {
                setting,
                average: Score(average),
                estimated_bytes: 1,
            })
            .to_vec(),
        encodes: vec![
            encode(28, 900, None),
            encode(
                29,
                417,
                Some(QualityScores {
                    average: Score(9460),
                    worst_scenes: Score(9280),
                }),
            ),
        ],
    };
    assert_eq!(
        report.summary(1000),
        "tried cq 28: 95.00, 30: 93.60; whole file with cq 28: 90.0 % of the original size; whole \
         file with cq 29: 94.60, worst scenes 92.80, 41.7 % of the original size"
    );
}
