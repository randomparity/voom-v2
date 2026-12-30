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
    CheckFinishedFileRequest, CheckFinishedFileResult, FileContent, StreamKind,
    VerifyArtifactExpectedFacts,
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

/// Drops the encoded packets for which `condition` holds. `FFmpeg` 8.0.1 drops none with `aselect`.
fn without_sound(condition: &str) -> String {
    format!("noise=drop={condition}")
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

    /// Twenty seconds of H.264 with few key frames and AAC, a picture, and subtitles that go on
    /// after the video.
    fn long(&self) {
        let video = "testsrc2=size=160x120:rate=25:duration=20";
        let inputs = [
            "-f",
            "lavfi",
            "-i",
            video,
            "-f",
            "lavfi",
            "-i",
            "sine=duration=20",
        ];
        let codecs = ["-c:v", "libx264", "-g", "250", "-c:a", "aac"];
        self.ffmpeg(&[&inputs[..], &codecs].concat(), "long.mp4");
        self.ffmpeg(&["-i", "long.mp4", "-frames:v", "1"], "cover.png");
        let text = "1\n00:00:01,000 --> 00:00:30,000\ntext\n";
        std::fs::write(self.path("text.srt"), text).unwrap();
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
            film_rebuilt: false,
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
    // FFmpeg 8.0 prints an error for a sound Opus track (#1358).
    let codecs = ["-c:v", "libsvtav1", "-preset", "12", "-c:a", "libopus"];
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

/// What an original can be made of, without being cut or damaged.
#[tokio::test]
async fn unusual_originals_pass_when_converted_completely() {
    let mp4 = ["-c", "copy", "-f", "mp4"];
    let copy = ["-map", "0", "-c", "copy"];
    let parts = ["-c", "copy", "-bsf:v", "av1_frame_split"];
    let sources: [(&str, Vec<&str>); 8] = [
        (
            "packets that are parts of pictures",
            [&["-i", "av1.mkv"][..], &parts].concat(),
        ),
        (
            "pauses of the same length in the audio",
            [&["-i", "pause.mkv"][..], &mp4].concat(),
        ),
        (
            "hidden start",
            [&["-ss", "3", "-i", "long.mp4"][..], &mp4].concat(),
        ),
        (
            "later start",
            [&["-i", "long.mp4", "-output_ts_offset", "30"][..], &mp4].concat(),
        ),
        (
            "late audio",
            [
                &["-i", "long.mp4", "-itsoffset", "3", "-i", "long.mp4"][..],
                &["-map", "0:v", "-map", "1:a"],
                &mp4,
            ]
            .concat(),
        ),
        (
            "changing frame rate",
            [
                "-i",
                "long.mp4",
                "-vf",
                "select='lt(mod(n,50),20)'",
                "-fps_mode",
                "vfr",
            ]
            .to_vec(),
        ),
        (
            "cover picture",
            [
                &[
                    "-i",
                    "long.mp4",
                    "-i",
                    "cover.png",
                    "-map",
                    "0",
                    "-map",
                    "1",
                ][..],
                &["-disposition:v:1", "attached_pic"],
                &mp4,
            ]
            .concat(),
        ),
        (
            "long subtitles",
            [
                &["-i", "long.mp4", "-i", "text.srt", "-map", "1"][..],
                &copy,
            ]
            .concat(),
        ),
    ];
    for (name, source) in sources {
        let files = Files::new();
        files.long();
        let av1 = ["-i", "long.mp4", "-c:v", "libsvtav1", "-preset", "12"];
        files.ffmpeg(&av1, "av1.mkv");
        let pause = ["-i", "long.mp4", "-c:v", "copy", "-c:a", "aac"];
        let filter = without_sound(r"between(mod(pts*tb\,6)\,4\,5)");
        let filter = ["-bsf:a", &filter];
        files.ffmpeg(&[&pause[..], &filter].concat(), "pause.mkv");
        files.ffmpeg(&source, "original.mkv");
        let maps = ["-i", "original.mkv", "-map", "0:V", "-map", "0:a"];
        let codecs = ["-c:v", "libsvtav1", "-preset", "12", "-c:a", "aac"];
        files.ffmpeg(&[&maps[..], &codecs].concat(), "finished.mkv");

        let result = files.check().await.unwrap();

        assert_eq!(result.problems, Vec::<String>::new(), "{name}: {result:?}");
    }
}

/// The control plane compares the number of tracks, so both files must be listed alike (#1298).
#[tokio::test]
async fn the_subtitles_of_both_files_are_listed() {
    let files = Files::new();
    files.long();
    let texts = ["-i", "long.mp4", "-i", "text.srt", "-i", "text.srt"];
    let maps = ["-map", "0", "-map", "1", "-map", "2", "-c", "copy"];
    files.ffmpeg(&[&texts[..], &maps].concat(), "original.mkv");
    let subtitles = |content: Option<FileContent>| {
        let streams = content.unwrap().streams.into_iter();
        let subtitles = streams.filter(|stream| stream.kind == StreamKind::Subtitle);
        subtitles.map(|stream| stream.frames).collect::<Vec<_>>()
    };
    for (kept, expected) in [
        (&["-map", "0"][..], vec![1, 1]),
        (&["-map", "0", "-map", "-0:s:1"], vec![1]),
        (&["-map", "0", "-map", "-0:s"], vec![]),
    ] {
        let codecs = ["-c:v", "libx265", "-c:a", "flac", "-c:s", "copy"];
        files.ffmpeg(
            &[&["-i", "original.mkv"], kept, &codecs].concat(),
            "finished.mkv",
        );

        let result = files.check().await.unwrap();

        assert_eq!(result.problems, Vec::<String>::new());
        assert_eq!(subtitles(result.original), [1, 1]);
        assert_eq!(subtitles(result.finished), expected);
    }
}

#[tokio::test]
async fn an_mp4_that_starts_late_is_found_when_cut() {
    let files = Files::new();
    files.long();
    let start = ["-i", "long.mp4", "-output_ts_offset", "30", "-c", "copy"];
    let format = ["-movflags", "+faststart", "-f", "mp4"];
    files.ffmpeg(&[&start[..], &format].concat(), "original.mkv");
    cut(&files.path("original.mkv"));

    let problems = files.check().await.unwrap().problems;

    assert!(
        problems
            .iter()
            .any(|p| p.starts_with("the original is cut")),
        "{problems:?}"
    );
}

#[tokio::test]
async fn missing_audio_is_found() {
    for missing in [r"between(pts*tb\,4\,7)", r"lt(pts*tb\,10)"] {
        let files = Files::new();
        files.original();
        let filter = without_sound(missing);
        let maps = ["-i", "original.mkv", "-map", "0:v", "-map", "0:a:0"];
        let codecs = ["-c:v", "copy", "-c:a", "aac", "-bsf:a", &filter];
        files.ffmpeg(&[&maps[..], &codecs].concat(), "finished.mkv");

        let problems = files.check().await.unwrap().problems;

        assert!(
            problems.len() == 1 && problems[0].starts_with("audio track 1 has sound"),
            "{missing}: {problems:?}"
        );
    }
}

/// The second track of the original has a pause from 4 to 8 seconds.
#[tokio::test]
async fn sound_lost_in_a_track_is_found_when_another_track_has_a_pause() {
    let files = Files::new();
    files.original();
    let pause = without_sound(r"between(pts*tb\,4\,8)");
    let copy = [
        "-i",
        "original.mkv",
        "-map",
        "0",
        "-c",
        "copy",
        "-c:a",
        "aac",
    ];
    files.ffmpeg(&[&copy[..], &["-bsf:a:1", &pause]].concat(), "pause.mkv");
    std::fs::rename(files.path("pause.mkv"), files.path("original.mkv")).unwrap();
    let maps = ["-i", "original.mkv", "-map", "0", "-c:v", "copy"];
    files.ffmpeg(&[&maps[..], &["-c:a", "aac"]].concat(), "finished.mkv");
    assert_eq!(files.check().await.unwrap().problems, Vec::<String>::new());

    for lost in [r"between(pts*tb\,9\,11)", r"between(pts*tb\,5\,7)"] {
        let lost = without_sound(lost);
        let codecs = ["-c:a", "aac", "-bsf:a:0", &lost];
        files.ffmpeg(&[&maps[..], &codecs].concat(), "finished.mkv");

        let problems = files.check().await.unwrap().problems;

        assert!(
            problems.len() == 1 && problems[0].starts_with("audio track 1 has sound"),
            "{lost}: {problems:?}"
        );
    }
}

/// The pictures that are left are at equal distances.
#[tokio::test]
async fn missing_pictures_are_found_wherever_they_are() {
    for filter in ["select='mod(n,2)'", "fps=5", "fps=1"] {
        let files = Files::new();
        files.original();
        let maps = ["-i", "original.mkv", "-map", "0:v", "-map", "0:a:0"];
        let codecs = ["-c:v", "libx264", "-fps_mode", "vfr", "-vf", filter];
        files.ffmpeg(&[&maps[..], &codecs].concat(), "finished.mkv");

        let problems = files.check().await.unwrap().problems;

        assert!(
            problems
                .iter()
                .any(|p| p.ends_with("video frames are missing")),
            "{filter}: {problems:?}"
        );
    }
}

/// `FFmpeg` guesses the frame rate from the start of a file.
#[tokio::test]
async fn pictures_are_counted_when_the_frame_rate_rises_later() {
    let files = Files::new();
    let video = "testsrc2=size=160x120:rate=60:duration=30";
    let slow_start = "select='gte(t,24)+not(mod(n,6))'";
    let source = ["-f", "lavfi", "-i", video, "-vf", slow_start];
    let times = ["-fps_mode", "passthrough", "-enc_time_base", "1:90000"];
    let codecs = ["-c:v", "libx264", "-video_track_timescale", "90000"];
    let mp4 = ["-f", "mp4"];
    files.ffmpeg(
        &[&source[..], &times, &codecs, &mp4].concat(),
        "original.mkv",
    );

    let whole = ["-i", "original.mkv", "-c:v", "libx265"];
    files.ffmpeg(&[&whole[..], &times].concat(), "finished.mkv");
    let problems = files.check().await.unwrap().problems;
    assert_eq!(problems, Vec::<String>::new());
    files.ffmpeg(&["-i", "original.mkv", "-c", "copy"], "finished.mkv");
    let problems = files.check().await.unwrap().problems;
    assert_eq!(problems, Vec::<String>::new());

    let slow = ["-i", "original.mkv", "-c:v", "libx264", "-vf", "fps=10"];
    files.ffmpeg(&slow, "finished.mkv");
    let problems = files.check().await.unwrap().problems;
    assert_eq!(
        problems,
        ["300 of the original's 600 video frames are missing"]
    );
}

/// Reading its packets shows no error. That is why its pictures were not all converted.
#[tokio::test]
async fn an_original_with_damaged_pictures_is_found() {
    let files = Files::new();
    files.original();
    let noise = ["-i", "original.mkv", "-map", "0:v", "-c", "copy"];
    let noise = [&noise[..], &["-bsf:v", "noise=amount=300"]].concat();
    files.ffmpeg(&noise, "damaged.mkv");
    std::fs::rename(files.path("damaged.mkv"), files.path("original.mkv")).unwrap();
    let codecs = ["-i", "original.mkv", "-c:v", "libx264", "-fps_mode", "vfr"];
    let half = [&codecs[..], &["-vf", "select='mod(n,2)'"]].concat();
    files.ffmpeg(&half, "finished.mkv");

    let result = files.check().await.unwrap();

    assert!(
        result
            .problems
            .iter()
            .any(|p| p.starts_with("the original is damaged")),
        "{result:?}"
    );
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
    assert!(problems[2].starts_with("audio track 1 has sound"));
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
            .any(|problem| problem
                .starts_with("the original is cut: it states that it ends at 12.0")),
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

/// The start of the first Opus packet of an MPEG transport stream.
fn first_opus_packet(bytes: &[u8]) -> usize {
    // The start of a packet group of a private stream.
    let group = bytes.windows(4).position(|start| start == [0, 0, 1, 0xbd]);
    let group = group.unwrap();
    let content = group + 9 + usize::from(bytes[group + 8]);
    // The control header: a fixed mark, which also says that two bytes about the start of the sound
    // follow the size. The size ends with a byte below 255.
    assert_eq!(bytes[content..content + 2], [0x7f, 0xf0]);
    let size = bytes[content + 2..].iter().position(|byte| *byte < 255);
    content + 3 + size.unwrap() + 2
}

/// `FFmpeg` 8.0 prints a message for a sound Opus track in Matroska (#1358). It is the same as for a
/// damaged packet, which it reports as another parser when it finds it while it opens the file.
#[tokio::test]
async fn a_damaged_opus_packet_is_a_problem() {
    let files = Files::new();
    let video = "testsrc2=size=160x120:rate=25:duration=4";
    let inputs = ["-f", "lavfi", "-i", video, "-f", "lavfi", "-i"];
    let codecs = ["sine=duration=4", "-c:v", "libx264", "-c:a", "libopus"];
    files.ffmpeg(&[&inputs[..], &codecs].concat(), "sound.ts");
    files.ffmpeg(&["-i", "sound.ts", "-c", "copy"], "sound.mkv");
    let codecs = ["-i", "sound.mkv", "-c:v", "libx264", "-c:a", "aac"];
    files.ffmpeg(&codecs, "finished.mkv");
    let stream = std::fs::read(files.path("sound.ts")).unwrap();
    let packet = &stream[first_opus_packet(&stream)..][..32];
    for source in ["sound.ts", "sound.mkv"] {
        let mut bytes = std::fs::read(files.path(source)).unwrap();
        std::fs::write(files.path("original.mkv"), &bytes).unwrap();
        let result = files.check().await.unwrap();
        assert_eq!(result.problems, Vec::<String>::new(), "{source}");

        let start = bytes.windows(32).position(|start| start == packet).unwrap();
        // Several frames in one packet, but their number is zero.
        bytes[start] |= 3;
        bytes[start + 1] = 0;
        std::fs::write(files.path("original.mkv"), &bytes).unwrap();
        let result = files.check().await.unwrap();
        assert!(!result.problems.is_empty(), "{source}");
    }
}
