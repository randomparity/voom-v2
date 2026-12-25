//! Checks real files with the installed `FFmpeg` (ADR 0183).

#![expect(
    clippy::unwrap_used,
    reason = "integration tests use unwrap for assertion plumbing"
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use voom_ffmpeg_worker::handler::{TranscodeVideoError, handle_check_finished_file};
use voom_ffmpeg_worker::{
    DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, observe_file_facts, preflight_from_process_env,
};
use voom_worker_protocol::{
    CheckFinishedFileRequest, CheckFinishedFileResult, StreamKind, VerifyArtifactExpectedFacts,
};

fn ffmpeg_config() -> FfmpegConfig {
    let preflight = preflight_from_process_env().unwrap();
    FfmpegConfig::new(
        preflight.ffmpeg_path,
        preflight.ffprobe_path,
        preflight.ffmpeg_version,
        DEFAULT_PROCESS_TIMEOUT,
    )
}

struct Files {
    dir: tempfile::TempDir,
    config: FfmpegConfig,
}

impl Files {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            config: ffmpeg_config(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn ffmpeg(&self, args: &[&str], output: &str) {
        let status = Command::new(&self.config.ffmpeg_path)
            .current_dir(self.dir.path())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .arg(output)
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Twelve seconds of video with 25 frames per second, and two audio tracks.
    fn original(&self) {
        let video = "testsrc2=size=160x120:rate=25:duration=12";
        let tone = "sine=duration=12";
        let inputs = ["-f", "lavfi", "-i", video, "-f", "lavfi", "-i", tone];
        let maps = ["-map", "0", "-map", "1", "-map", "1"];
        let codecs = ["-c:v", "libx265", "-x265-params", "log-level=error"];
        self.ffmpeg(
            &[&inputs[..], &maps, &codecs, &["-c:a", "flac"]].concat(),
            "original.mkv",
        );
    }

    async fn check(&self) -> Result<CheckFinishedFileResult, TranscodeVideoError> {
        let original = self.path("original.mkv");
        let facts = observe_file_facts(&original).await.unwrap();
        let expected = VerifyArtifactExpectedFacts {
            size_bytes: facts.size_bytes,
            content_hash: facts.content_hash,
            modified_at: None,
            local_file_key: None,
        };
        self.check_with(expected).await
    }

    async fn check_with(
        &self,
        original_expected: VerifyArtifactExpectedFacts,
    ) -> Result<CheckFinishedFileResult, TranscodeVideoError> {
        let text = |name| self.path(name).to_string_lossy().into_owned();
        let request = CheckFinishedFileRequest {
            finished_path: text("finished.mkv"),
            original_path: text("original.mkv"),
            original_expected,
        };
        handle_check_finished_file(&request, &self.config).await
    }
}

/// Overwrite a tenth of the file from its middle.
fn damage(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let half = bytes.len() / 2;
    let tenth = bytes.len() / 10;
    bytes[half..half + tenth].fill(0);
    std::fs::write(path, bytes).unwrap();
}

fn cut(path: &Path) {
    let bytes = std::fs::read(path).unwrap();
    std::fs::write(path, &bytes[..bytes.len() / 2]).unwrap();
}

#[tokio::test]
async fn a_complete_conversion_passes() {
    let files = Files::new();
    files.original();
    // One of the two audio tracks is left out.
    let maps = ["-i", "original.mkv", "-map", "0:v", "-map", "0:a:0"];
    let codecs = ["-c:v", "libsvtav1", "-preset", "12", "-c:a", "aac"];
    files.ffmpeg(&[&maps[..], &codecs].concat(), "finished.mkv");

    let result = files.check().await.unwrap();

    assert_eq!(result.problems, Vec::<String>::new());
    let original = result.original.unwrap();
    assert_eq!(original.stated_ms, Some(12_000));
    let kinds: Vec<_> = original.streams.iter().map(|stream| stream.kind).collect();
    assert_eq!(
        kinds,
        [StreamKind::Video, StreamKind::Audio, StreamKind::Audio]
    );
    let finished = result.finished.unwrap();
    assert_eq!(finished.streams.len(), 2);
    for video in [&original.streams[0], &finished.streams[0]] {
        assert_eq!((video.frames, video.end_ms), (300, 12_000));
    }
}

#[tokio::test]
async fn a_shorter_finished_file_is_found() {
    let files = Files::new();
    files.original();
    files.ffmpeg(
        &["-i", "original.mkv", "-t", "8", "-map", "0", "-c", "copy"],
        "finished.mkv",
    );

    let problems = files.check().await.unwrap().problems;

    assert!(
        problems[0].starts_with("the video ends at 8."),
        "{problems:?}"
    );
    assert!(problems[1].ends_with("video frames are missing"));
    assert!(problems[2].starts_with("audio track 1 ends at"));
}

/// `FFmpeg` ends without a failure for such a file.
#[tokio::test]
async fn a_damaged_finished_file_is_found() {
    let files = Files::new();
    files.original();
    std::fs::copy(files.path("original.mkv"), files.path("finished.mkv")).unwrap();
    damage(&files.path("finished.mkv"));

    let result = files.check().await.unwrap();

    assert!(result.finished.unwrap().errors > 0);
    assert!(
        result.problems[0].starts_with("decoding the finished file gave"),
        "{:?}",
        result.problems
    );
}

#[tokio::test]
async fn a_cut_original_is_found_and_ends_the_check() {
    let files = Files::new();
    files.original();
    cut(&files.path("original.mkv"));

    let result = files.check().await.unwrap();

    assert!(result.finished.is_none());
    assert!(
        result
            .problems
            .iter()
            .any(|problem| problem.starts_with("the original is cut: it states a length of 12.0")),
        "{:?}",
        result.problems
    );
}

#[tokio::test]
async fn a_changed_original_is_not_compared() {
    let files = Files::new();
    files.original();
    let expected = VerifyArtifactExpectedFacts {
        size_bytes: std::fs::metadata(files.path("original.mkv")).unwrap().len(),
        content_hash: "blake3:other".to_owned(),
        modified_at: None,
        local_file_key: None,
    };

    let result = files.check_with(expected).await.unwrap();

    assert_eq!(
        result.problems,
        ["the original has changed since it was scanned"]
    );
    assert!(result.original.is_none());
}

#[tokio::test]
async fn a_finished_file_that_cannot_be_opened_is_an_error() {
    let files = Files::new();
    files.original();

    files.check().await.unwrap_err();
}
