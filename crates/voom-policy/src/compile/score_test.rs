use voom_core::quality_score::QualityLimit;

use crate::compile_policy;
use crate::compiled::{CompiledScoreVideoOperation, OnLow};

fn compiled(block: &str) -> Result<CompiledScoreVideoOperation, Vec<String>> {
    policy(&format!("phase quality {{ score video {{\n{block}\n}} }}"))
}

fn policy(phases: &str) -> Result<CompiledScoreVideoOperation, Vec<String>> {
    match compile_policy(&format!("policy \"p\" {{\n{phases}\n}}")) {
        Ok(output) => Ok(output.policy.score_video().unwrap().clone()),
        Err(error) => Err(error
            .diagnostics
            .into_iter()
            .map(|d| format!("{}:{} {}", d.code, d.location.line, d.message))
            .collect()),
    }
}

fn limits(limits: &[&str]) -> Vec<QualityLimit> {
    limits.iter().map(|limit| limit.parse().unwrap()).collect()
}

#[test]
fn reads_the_statement_of_the_design() {
    let score = compiled(
        "require vmaf.average >= 93\nrequire banding.added <= 2.5\nrecord xpsnr\non_low: report",
    )
    .unwrap();
    assert_eq!(
        score,
        CompiledScoreVideoOperation {
            require: limits(&["vmaf.average >= 93", "banding.added <= 2.5"]),
            record: vec!["xpsnr".to_owned()],
            on_low: OnLow::Report,
        }
    );
    assert_eq!(score.scorers(), ["banding", "vmaf", "xpsnr"]);
    assert!(!score.needs_review());
}

#[test]
fn a_missed_limit_goes_to_review_unless_said_otherwise() {
    let score = compiled("require acme.faces.found >= 1\nrequire acme.faces.lost <= 0").unwrap();
    assert_eq!(score.on_low, OnLow::Review);
    assert!(score.needs_review());
    assert_eq!(score.scorers(), ["acme.faces"]);

    let numbers_only = compiled("record xpsnr").unwrap();
    assert!(!numbers_only.needs_review());
}

#[test]
fn refuses_what_cannot_be_scored_or_kept() {
    for (block, expected) in [
        ("", "needs a `require` or a `record`"),
        ("require vmaf >= 93", "is not a limit such as"),
        ("require vmaf.mean >= 93", "has no measure `mean`"),
        ("require vmaf.average <= 93", "needs `>=`"),
        ("require vmaf.average >= 101", "not between 0 and 100"),
        ("require vmav.average >= 93", "`vmav` needs a prefix"),
        ("require Acme.x.y >= 93", "`Acme.x` is not a name"),
        (
            "require vmaf.average >= 93\nrequire vmaf.average >= 94",
            "`vmaf.average` has two limits",
        ),
        (
            "require vmaf.average >= 93 require banding.added <= 2",
            "is not a limit such as",
        ),
        ("require vmaf.average >= 93 { a b }", "has no block"),
        ("record faces", "needs a prefix"),
        ("record xpsnr.average", "write `record xpsnr`"),
        ("record xpsnr\nrecord xpsnr", "is there twice"),
        ("record vmaf\nrequire vmaf.average >= 93", "already records"),
        ("require vmaf.average >= 93\nrecord vmaf", "already records"),
        ("record vmaf\non_low: review", "`on_low` needs a `require`"),
        (
            "require vmaf.average >= 93\non_low: delete",
            "must be review or report",
        ),
        (
            "require vmaf.average >= 93\non_low: review\non_low: review",
            "`on_low` is there twice",
        ),
        ("require vmaf.average >= 93\nmaximum 3", "has no `maximum`"),
    ] {
        let problems = compiled(block).unwrap_err();
        assert_eq!(problems.len(), 1, "{block}: {problems:?}");
        assert!(
            problems[0].starts_with("invalid_score_video:"),
            "{problems:?}"
        );
        assert!(problems[0].contains(expected), "{block}: {problems:?}");
    }
}

#[test]
fn names_the_line_of_every_problem() {
    let problems = compiled("require vmaf.average >= 101\nrecord vmaf\nrecord faces").unwrap_err();
    let places: Vec<_> = problems
        .iter()
        .map(|p| p.split(' ').next().unwrap())
        .collect();
    assert_eq!(places, ["invalid_score_video:3", "invalid_score_video:5"]);
}

#[test]
fn needs_the_word_video_and_a_block() {
    for (statement, expected) in [
        ("score video", "needs a block"),
        ("score audio { record vmaf }", "only `score video`"),
        ("score { record vmaf }", "only `score video`"),
    ] {
        let problems = policy(&format!("phase quality {{\n{statement}\n}}")).unwrap_err();
        assert!(problems[0].contains(expected), "{statement}: {problems:?}");
    }
}

const SCORE: &str = "score video {\n record vmaf\n }";

#[test]
fn needs_a_phase_of_its_own() {
    for phase in [
        format!("phase one {{\n container mkv\n {SCORE}\n }}"),
        format!("phase one {{\n verify artifact\n {SCORE}\n }}"),
        format!("phase one {{\n {SCORE}\n {SCORE}\n }}"),
        format!("phase one {{\n when video.codec == \"hevc\" {{\n {SCORE}\n }}\n }}"),
    ] {
        let problems = policy(&phase).unwrap_err();
        assert!(
            problems
                .iter()
                .all(|p| p.starts_with("score_video_needs_own_phase:")),
            "{phase}: {problems:?}"
        );
    }
}

#[test]
fn no_later_phase_changes_the_file() {
    let score = format!("phase quality {{\n {SCORE}\n }}");
    let video = "phase video {\n transcode video to hevc\n }";
    let refused = |phases: &str| {
        let problems = policy(phases).unwrap_err();
        assert_eq!(problems.len(), 1, "{phases}: {problems:?}");
        assert!(
            problems[0].starts_with("score_video_not_last:"),
            "{problems:?}"
        );
        problems[0].clone()
    };
    let problem = refused(&format!("{score}\n{video}"));
    assert!(
        problem.contains("let phase `quality` depend on `video`"),
        "{problem}"
    );
    refused(&format!("{score}\nphase tag {{\n set_tag \"a\" \"b\"\n }}"));
    refused(&format!("{score}\nphase again {{\n {SCORE}\n }}"));
    refused(&format!(
        "{score}\nphase some {{\n when video.codec == \"hevc\" {{\n container mkv\n }}\n }}"
    ));

    // The order of the phases counts, not their place in the text.
    policy(&format!(
        "phase quality {{\n depends_on: [video]\n {SCORE}\n }}\n{video}"
    ))
    .unwrap();
    policy(&format!("{score}\nphase verify {{\n verify artifact\n }}")).unwrap();
}
