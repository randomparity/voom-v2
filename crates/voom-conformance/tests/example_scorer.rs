//! Runs the example scorer, and broken ones, through the checks for scorer authors.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests use unwrap for assertion plumbing"
)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;
use voom_conformance::Harness;
use voom_conformance::scorer_suite::{ScoredFiles, ScorerReport, run};
use voom_worker_protocol::{Hundredths, PictureChanges, PictureSize};

const PLAIN: PictureChanges = PictureChanges {
    deinterlaced: false,
    new_size: None,
};

fn tool(name: &str) -> PathBuf {
    let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|folder| folder.join(name))
        .find(|path| path.is_file());
    assert!(found.is_some(), "{name} is not installed");
    found.unwrap()
}

fn example_folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/quality-scorer")
}

struct Bench(tempfile::TempDir);

impl Bench {
    /// With the original `old.mkv`: 9 seconds, the last 4 of them darker.
    fn new() -> Self {
        let bench = Self(tempfile::tempdir().unwrap());
        let source =
            "testsrc2=size=320x180:rate=25:duration=9,eq=brightness='-0.2*gte(t,5)':eval=frame";
        bench.ffmpeg(&["-f", "lavfi", "-i", source], "old.mkv");
        bench
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn ffmpeg(&self, args: &[&str], output: &str) {
        let status = Command::new(tool("ffmpeg"))
            .current_dir(self.0.path())
            .args(["-nostdin", "-v", "error"])
            .args(args)
            .args(["-c:v", "ffv1", output])
            .status()
            .unwrap();
        assert!(status.success());
    }

    async fn check(&self, script: &Path, new: &str, changes: PictureChanges) -> ScorerReport {
        let files = ScoredFiles {
            converted: self.path(new),
            original: self.path("old.mkv"),
            changes,
        };
        let harness = Harness::new(tool("python3"))
            .args([OsString::from("-B"), script.into()])
            .clean_env()
            .env("VOOM_FFMPEG_BIN", tool("ffmpeg").to_str().unwrap());
        run(&harness, &files).await.unwrap()
    }

    async fn example(&self, new: &str, changes: PictureChanges) -> ScorerReport {
        let script = example_folder().join("ssim_scorer.py");
        let report = self.check(&script, new, changes).await;
        assert!(report.checks.all_passed(), "{:#?}", report.checks.failed);
        report
    }

    /// Checks a scorer whose function `score` is `body`.
    async fn broken(&self, body: &str) -> Vec<String> {
        let script = self.path("broken.py");
        let example = json!(example_folder());
        let text = format!(
            "import sys\nsys.path.insert(0, {example})\nimport voom_worker\n\
             measure = {{'name': 'size', 'better': 'higher', 'min': 0, 'max': 1, 'meaning': 'test'}}\n\
             scorer = {{'name': 'test.broken', 'version': '1', 'measures': [measure]}}\n\
             def result(value):\n    \
                 open(request['converted_path'], 'rb').close()\n    \
                 score = {{'scorer': 'test.broken', 'version': '1', 'values': {{'size': value}}}}\n    \
                 return {{'scores': [score]}}\n\
             def score(given, progress):\n    \
                 global request\n    \
                 request = given\n    \
                 {body}\n\
             voom_worker.run([scorer], score)\n"
        );
        std::fs::write(&script, text).unwrap();
        let report = self.check(&script, "old.mkv", PLAIN).await;
        report
            .checks
            .failed
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }
}

fn values(report: &ScorerReport) -> [Hundredths; 2] {
    let values = &report.scores[0].values;
    [values["average"], values["worst_scene"]]
}

#[tokio::test]
async fn example_finds_the_scene_that_got_worse() {
    let bench = Bench::new();
    bench.ffmpeg(
        &["-i", "old.mkv", "-vf", "boxblur=8:enable='lt(t,4)'"],
        "new.mkv",
    );

    let same = bench.example("old.mkv", PLAIN).await;
    let worse = bench.example("new.mkv", PLAIN).await;

    assert_eq!(values(&same), [Hundredths(10_000); 2]);
    let [average, worst] = values(&worse);
    assert!(
        worst < average && average < Hundredths(10_000),
        "{worst} {average}"
    );
    let weakest = &worse.scores[0].weakest_scenes[0];
    assert_eq!((weakest.start_ms, weakest.length_ms), (0, 4000));
}

#[tokio::test]
async fn example_repeats_what_the_conversion_changed_on_purpose() {
    let bench = Bench::new();
    let filter = "bwdif=mode=send_frame:deint=interlaced,scale=160:90";
    bench.ffmpeg(
        &[
            "-i",
            "old.mkv",
            "-vf",
            "setfield=tff,tinterlace=interleave_top,setfield=tff",
        ],
        "woven.mkv",
    );
    std::fs::rename(bench.path("woven.mkv"), bench.path("old.mkv")).unwrap();
    bench.ffmpeg(&["-i", "old.mkv", "-vf", filter], "new.mkv");

    let changes = PictureChanges {
        deinterlaced: true,
        new_size: Some(PictureSize {
            width: 160,
            height: 90,
        }),
    };
    let report = bench.example("new.mkv", changes).await;

    let [average, _] = values(&report);
    assert!(average > Hundredths(9_900), "{average}");
}

#[tokio::test]
async fn example_does_not_score_videos_of_different_length() {
    let bench = Bench::new();
    bench.ffmpeg(&["-i", "old.mkv", "-frames:v", "200"], "new.mkv");

    let script = example_folder().join("ssim_scorer.py");
    let report = bench.check(&script, "new.mkv", PLAIN).await;

    assert!(report.scores.is_empty());
    let (_, problem) = &report.checks.failed[0];
    assert!(problem.contains("the files have 200 and 225"), "{problem}");
}

#[tokio::test]
async fn checks_find_what_is_wrong_with_a_scorer() {
    let bench = Bench::new();
    let scored = [
        "scorer::scores_every_listed_scorer",
        "scorer::still_scores_after_a_failure",
    ];

    assert_eq!(bench.broken("return result(50)").await, [""; 0]);
    assert_eq!(bench.broken("return result(101)").await, scored);
    assert_eq!(bench.broken("raise ValueError('no')").await, scored);
    let silent = [
        "scorer::scores_every_listed_scorer",
        "scorer::reports_a_missing_file",
        "scorer::still_scores_after_a_failure",
    ];
    assert_eq!(bench.broken("return {'scores': []}").await, silent);
    let missing = "request = {'converted_path': '/dev/null'}; return result(50)";
    assert_eq!(
        bench.broken(missing).await,
        ["scorer::reports_a_missing_file"]
    );
    let changing = "open(given['original_path'], 'ab').write(b'x'); return result(50)";
    assert_eq!(
        bench.broken(changing).await,
        ["scorer::leaves_the_files_alone"]
    );
}

#[tokio::test]
async fn a_worker_without_scorers_fails() {
    let bench = Bench::new();
    let files = ScoredFiles {
        converted: bench.path("old.mkv"),
        original: bench.path("old.mkv"),
        changes: PLAIN,
    };

    let report = run(&Harness::new(env!("CARGO_BIN_EXE_echo-worker")), &files)
        .await
        .expect("the worker starts");

    assert_eq!(report.checks.failed[0].0, "scorer::lists_scorers");
}
