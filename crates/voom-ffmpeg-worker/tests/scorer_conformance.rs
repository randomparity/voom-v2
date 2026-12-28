//! The built-in scorers pass the checks for scorers of other authors (ADR 0189).

#![expect(
    clippy::unwrap_used,
    reason = "integration tests use unwrap for assertion plumbing"
)]

use std::process::Command;

use voom_conformance::Harness;
use voom_conformance::scorer_suite::{LONGEST_SILENCE, ScoredFiles, run};
use voom_ffmpeg_worker::preflight_from_process_env;
use voom_worker_protocol::PictureChanges;

#[tokio::test]
async fn built_in_scorers_pass_the_checks() {
    let preflight = preflight_from_process_env().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let video = folder.path().join("video.mkv");
    let status = Command::new(&preflight.ffmpeg_path)
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
        .args(["testsrc2=size=640x360:rate=25:duration=4", "-c:v", "ffv1"])
        .arg(&video)
        .status()
        .unwrap();
    assert!(status.success());
    let harness = Harness::new(env!("CARGO_BIN_EXE_voom-ffmpeg-worker"))
        .clean_env()
        .env("VOOM_FFMPEG_BIN", preflight.ffmpeg_path.to_str().unwrap())
        .env("VOOM_FFPROBE_BIN", preflight.ffprobe_path.to_str().unwrap());
    let files = ScoredFiles {
        converted: video.clone(),
        original: video,
        changes: PictureChanges::default(),
    };

    let report = run(&harness, &files, LONGEST_SILENCE).await.unwrap();

    assert!(report.checks.all_passed(), "{:#?}", report.checks.failed);
    assert_eq!(report.scores.len(), preflight.scorers.len());
}
