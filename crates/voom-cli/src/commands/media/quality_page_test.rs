use serde_json::json;
use voom_control_plane::file::{Decision, ScoredScene, ScorerOutcome, TakePicturesResult};
use voom_core::quality_score::QualityLimit;

use super::*;

fn scored(scorer: &str, values: &[(&str, f64)]) -> ScorerOutcome {
    let measures = values.iter().map(|(name, value)| ScoredMeasure {
        name: (*name).to_owned(),
        value: *value,
        better: Better::Higher,
        min: 0,
        max: 100,
        meaning: format!("how good {name} is"),
    });
    ScorerOutcome {
        scorer: scorer.to_owned(),
        state: ScorerState::Scored {
            version: "1".to_owned(),
            scored_at: "2026-01-01T00:00:00Z".to_owned(),
            measures: measures.collect(),
            weakest_scenes: Vec::new(),
        },
    }
}

fn check(verdict: Option<QualityVerdict>, scorers: Vec<ScorerOutcome>) -> QualityCheck {
    QualityCheck {
        check: 1,
        file_version_id: 2,
        original_version_id: 1,
        path: None,
        requested_at: "2026-01-01T00:00:00Z".to_owned(),
        job: None,
        limits: Vec::new(),
        needs_review: false,
        verdict,
        decision: None,
        failed: None,
        advice: None,
        missed: Vec::new(),
        scorers,
    }
}

fn file(path: &str, check: Option<QualityCheck>) -> ReportedFile {
    ReportedFile {
        path: path.to_owned(),
        original_bytes: 4_000_000_000,
        converted_bytes: 500_000_000,
        check,
        scenes: Vec::new(),
    }
}

fn scene(pictures: Result<TakePicturesResult, String>) -> ReportedScene {
    ReportedScene {
        scorer: "vmaf".to_owned(),
        scene: ScoredScene {
            measure: "worst_scenes".to_owned(),
            start_ms: 3_661_000,
            length_ms: 4000,
            value: 71.5,
        },
        pictures,
    }
}

fn of(files: Vec<ReportedFile>) -> String {
    let report = QualityReport {
        files,
        not_converted: 0,
    };
    page(JobId(7), &report)
}

fn position(page: &str, text: &str) -> usize {
    let found = page.find(text);
    assert!(found.is_some(), "`{text}` is not in {page}");
    found.unwrap_or_default()
}

#[test]
fn text_from_elsewhere_stays_text() {
    let bad = "<script>\"'&\u{202e}\u{1b}[2J";
    let mut hostile = check(Some(QualityVerdict::Low), vec![scored(bad, &[(bad, 1.0)])]);
    hostile.missed = vec![bad.to_owned()];
    hostile.failed = Some(bad.to_owned());
    hostile.advice = Some(bad.to_owned());
    hostile.scorers.push(ScorerOutcome {
        scorer: bad.to_owned(),
        state: ScorerState::Failed {
            reason: bad.to_owned(),
        },
    });
    let mut film = file(&format!("/films/{bad}/{bad}.mkv"), Some(hostile));
    film.scenes = vec![scene(Err(bad.to_owned()))];
    film.scenes[0].scorer = bad.to_owned();
    film.scenes[0].scene.measure = bad.to_owned();

    let page = of(vec![film]);

    for absent in ["<script", "\u{202e}", "\u{1b}", "\"'&"] {
        assert!(!page.contains(absent), "{absent:?} is in {page}");
    }
    let shown = "&lt;script&gt;&quot;&#39;&amp;\u{fffd}\u{fffd}[2J";
    // Title of the row, of the section, twice in its path, twice as a failure, a miss, advice, two
    // names of each column and meaning, a scene and its reason.
    assert!(page.matches(shown).count() >= 14, "{page}");
    position(&page, "default-src 'none'; img-src data:;");
}

#[test]
fn files_that_need_a_look_come_first_and_are_open() {
    let mut accepted = check(Some(QualityVerdict::Low), Vec::new());
    accepted.decision = Some(Decision {
        accepted: true,
        decided_at: "2026-01-01T00:00:00Z".to_owned(),
    });
    let waiting = ScorerOutcome {
        scorer: "vmaf".to_owned(),
        state: ScorerState::Waiting,
    };
    let page = of(vec![
        file(
            "/a/passed.mkv",
            Some(check(Some(QualityVerdict::Passed), Vec::new())),
        ),
        file("/a/nothing.mkv", None),
        file("/a/accepted.mkv", Some(accepted)),
        file("/a/plain.mkv", Some(check(None, vec![scored("vmaf", &[])]))),
        file("/a/waiting.mkv", Some(check(None, vec![waiting]))),
        file(
            "/a/low.mkv",
            Some(check(Some(QualityVerdict::Low), Vec::new())),
        ),
    ]);
    let order = [
        ("low", "✕</i>Too low", " open"),
        ("nothing", "!</i>Not scored", " open"),
        ("waiting", "…</i>Waiting", " open"),
        ("accepted", "✓</i>Accepted by you", ""),
        ("plain", "·</i>No limits", ""),
        ("passed", "✓</i>Passed", ""),
    ];
    for (number, (name, badge, open)) in order.iter().enumerate() {
        let start = position(&page, &format!("<details id=\"f{number}\"{open}><summary>"));
        let summary = &page[start..start + page[start..].find("</summary>").unwrap_or(0)];
        assert!(summary.contains(&format!("{name}.mkv")), "{summary}");
        assert!(summary.contains(badge), "{summary}");
        position(&page, &format!("<a href=\"#f{number}\">{name}.mkv</a>"));
    }
}

#[test]
fn values_have_their_limits_and_sizes_their_change() {
    let limit = |text: &str| text.parse::<QualityLimit>();
    let mut low = check(
        Some(QualityVerdict::Low),
        vec![scored(
            "vmaf",
            &[("average", 92.99), ("worst_scenes", 88.0)],
        )],
    );
    low.limits.extend(
        ["vmaf.average >= 93", "vmaf.worst_scenes >= 88"]
            .map(limit)
            .into_iter()
            .flatten(),
    );
    let mut other = check(None, vec![scored("acme.faces", &[("found", 7.0)])]);
    other.limits.extend(limit("acme.faces.found <= 7"));
    let mut larger = file("/b.mkv", Some(other));
    larger.converted_bytes = 5_000_000_000;
    let page = of(vec![file("/a.mkv", Some(low)), larger]);

    position(
        &page,
        "<td class=\"n\">–</td><td class=\"n missed\"><span aria-hidden=\"true\">✕ </span>92.99\
         <small>wanted ≥ 93.00</small></td><td class=\"n\">88.00<small>wanted ≥ 88.00</small></td>",
    );
    position(
        &page,
        "<td class=\"n\">7.00<small>wanted ≤ 7.00</small></td><td class=\"n\">–</td>",
    );
    position(
        &page,
        "4.0 GB</td><td class=\"n\">500.0 MB</td><td class=\"n\">88\u{a0}% less</td>",
    );
    position(&page, "5.0 GB</td><td class=\"n\">25\u{a0}% more</td>");
    position(&page, "<b>8.0 GB → 5.5 GB</b>size, 31\u{a0}% less");
    position(
        &page,
        "<b>acme.faces found</b>, 0 to 100, higher is better: how good found is",
    );
}

#[test]
fn a_scene_has_both_pictures_or_the_reason() {
    let pictures = json!({"original": "/9j/AAAA", "converted": "/9j/BBBB"});
    let mut film = file("/a.mkv", Some(check(None, vec![scored("vmaf", &[])])));
    film.scenes = vec![
        scene(serde_json::from_value(pictures).map_err(|error| error.to_string())),
        scene(Err("the original is no longer there".to_owned())),
    ];
    let page = of(vec![film]);
    position(&page, "At 1:01:03: vmaf worst_scenes is 71.50</legend>");
    position(
        &page,
        "alt=\"Original, At 1:01:03: vmaf worst_scenes is 71.50\" src=\"data:image/jpeg;base64,/9j/AAAA\"",
    );
    position(&page, "src=\"data:image/jpeg;base64,/9j/BBBB\"");
    position(&page, "No pictures: the original is no longer there");
    assert_eq!(page.matches("<fieldset").count(), 1);
}

#[test]
fn a_failure_is_told_once() {
    let failed = |scorer: &str, reason: &str| ScorerOutcome {
        scorer: scorer.to_owned(),
        state: ScorerState::Failed {
            reason: reason.to_owned(),
        },
    };
    let scorers = vec![failed("banding", "too small"), failed("xpsnr", "HDR")];
    let mut check = check(Some(QualityVerdict::NotScored), scorers);
    check.missed = vec!["banding.added has no value: too small".to_owned()];
    let page = of(vec![file("/a.mkv", Some(check))]);
    assert_eq!(page.matches("too small").count(), 1, "{page}");
    position(&page, "<p>xpsnr failed: HDR</p>");
}

#[test]
fn a_job_without_converted_files_has_a_page_too() {
    let report = QualityReport {
        files: Vec::new(),
        not_converted: 2,
    };
    let page = page(JobId(7), &report);
    position(&page, "<b>0</b>converted files");
    position(&page, "2 other files of the job");
    assert!(!page.contains("<table"));
}
