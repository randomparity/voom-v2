//! Quality targets with a real ffmpeg. A build without libvmaf is a logged skip.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "conformance tests use unwrap/expect for assertion plumbing"
)]
#![expect(clippy::print_stderr, reason = "a skipped test says why")]

use std::path::{Path, PathBuf};
use std::process::Command;

use voom_core::{OnConflict, QualityMetric, QualityTarget};
use voom_ffmpeg_worker::{
    DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, TranscodeVideoError, handle_transcode_video,
    preflight_from_process_env,
};
use voom_worker_protocol::{
    KeptOriginal, OriginalKeptReason, TranscodeVideoExpectedFacts, TranscodeVideoInput,
    TranscodeVideoOutput, TranscodeVideoProfile, TranscodeVideoRequest, TranscodeVideoResult,
    TranscodedVideo,
};

struct Bench {
    metric: QualityMetric,
    folder: tempfile::TempDir,
    config: FfmpegConfig,
}

/// `None` when this ffmpeg cannot measure `metric`.
fn bench(metric: QualityMetric) -> Option<Bench> {
    let preflight = preflight_from_process_env().expect("ffmpeg preflight");
    if !preflight.quality_metrics.contains(&metric) {
        eprintln!("SKIP: this ffmpeg cannot measure {}", metric.as_str());
        return None;
    }
    Some(Bench {
        metric,
        folder: tempfile::tempdir().unwrap(),
        config: FfmpegConfig::new(
            preflight.ffmpeg_path,
            preflight.ffprobe_path,
            preflight.ffmpeg_version,
            DEFAULT_PROCESS_TIMEOUT,
        )
        .with_scoring_threads(4),
    })
}

const TURN: &str = "h264_metadata=display_orientation=insert:rotate=180";

/// One half of a video that changes midway.
#[derive(Clone, Copy)]
struct Part {
    size: &'static str,
    pixel_format: &'static str,
    matrix: &'static str,
    primaries: &'static str,
    range: &'static str,
    turned: bool,
}

const fn part(size: &'static str, colour: &'static str) -> Part {
    Part {
        size,
        pixel_format: "yuv420p",
        matrix: colour,
        primaries: colour,
        range: "tv",
        turned: false,
    }
}

impl Bench {
    fn source(&self, arguments: &[&str]) -> PathBuf {
        let path = self.folder.path().join("source.mkv");
        let status = Command::new(&self.config.ffmpeg_path)
            .args(["-y", "-v", "error"])
            .args(arguments)
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    /// Four seconds of each part, in one stream.
    fn changing(&self, parts: [Part; 2], filters: &str) -> PathBuf {
        let mut joined = Vec::new();
        for Part {
            size,
            pixel_format,
            matrix,
            primaries,
            range,
            turned,
        } in parts
        {
            let part = self.folder.path().join("part.h264");
            let status = Command::new(&self.config.ffmpeg_path)
                .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("testsrc2=size={size}:rate=50:duration=4"))
                .args(["-vf", filters, "-c:v", "libx264", "-crf", "8", "-bf", "0"])
                .args(["-flags", "+ildct", "-pix_fmt", pixel_format])
                .args(["-colorspace", matrix, "-color_primaries", primaries])
                .args(["-color_trc", primaries, "-color_range", range])
                .args(["-bsf:v", if turned { TURN } else { "null" }])
                .arg(&part)
                .status()
                .unwrap();
            assert!(status.success());
            joined.extend(std::fs::read(part).unwrap());
        }
        let file = self.folder.path().join("joined.h264");
        std::fs::write(&file, joined).unwrap();
        let times = ["-c", "copy", "-bsf:v", "setts=ts=N/25/TB"];
        let input = ["-r", "25", "-i", file.to_str().unwrap()];
        self.source(&[&input[..], &times].concat())
    }

    /// The new video of the last conversion.
    fn result(&self) -> PathBuf {
        self.folder.path().join("result.mkv")
    }

    fn frames(&self, path: &Path) -> usize {
        let output = Command::new(&self.config.ffprobe_path)
            .args(["-v", "error", "-select_streams", "v:0", "-count_packets"])
            .args(["-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        let count = String::from_utf8(output.stdout).unwrap();
        count.trim().trim_end_matches(',').parse().unwrap()
    }

    /// The mean square error between the stored pictures of two videos, whatever their colour tags.
    fn difference(&self, one: &Path, other: &Path) -> u64 {
        let pictures = |path: &Path| {
            let output = Command::new(&self.config.ffmpeg_path)
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(path)
                .args(["-vf", "setparams=colorspace=unknown", "-pix_fmt", "yuv420p"])
                .args(["-fps_mode", "passthrough", "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(output.status.success());
            output.stdout
        };
        let (one, other) = (pictures(one), pictures(other));
        assert_eq!(one.len(), other.len());
        let errors = one
            .iter()
            .zip(&other)
            .map(|(a, b)| u64::from(a.abs_diff(*b)).pow(2));
        errors.sum::<u64>() / one.len() as u64
    }

    async fn run(
        &self,
        source: &Path,
        target: QualityTarget,
        max_size_percent: Option<u32>,
    ) -> TranscodeVideoResult {
        self.try_run(source, target, max_size_percent)
            .await
            .unwrap()
    }

    async fn try_run(
        &self,
        source: &Path,
        target: QualityTarget,
        max_size_percent: Option<u32>,
    ) -> Result<TranscodeVideoResult, TranscodeVideoError> {
        let staging = tempfile::tempdir_in(self.folder.path()).unwrap().keep();
        let bytes = std::fs::read(source).unwrap();
        let request = TranscodeVideoRequest {
            input: TranscodeVideoInput {
                path: source.display().to_string(),
                expected: TranscodeVideoExpectedFacts {
                    size_bytes: bytes.len() as u64,
                    content_hash: format!("blake3:{}", blake3::hash(&bytes).to_hex()),
                    modified_at: None,
                    local_file_key: None,
                },
                video_codec: None,
                video_pixel_format: None,
            },
            output: TranscodeVideoOutput {
                staging_root: staging.display().to_string(),
                path: staging.join("result.mkv").display().to_string(),
                container: "mkv".to_owned(),
                video_codec: "hevc".to_owned(),
                overwrite: false,
            },
            profile: TranscodeVideoProfile {
                crf: None,
                preset: Some("ultrafast".to_owned()),
                max_size_percent,
                quality_target: Some(target),
                ..TranscodeVideoProfile::default_hevc()
            },
            hardware_assignment: None,
            copy_video: false,
            keep_every_frame: false,
            tag: None,
        };
        let result = handle_transcode_video(&request, &self.config).await?;
        // Only the new file is left, and nothing when the original is kept.
        let left: Vec<_> = std::fs::read_dir(&staging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        match &result {
            TranscodeVideoResult::Transcoded(_) => assert_eq!(left, ["result.mkv"]),
            TranscodeVideoResult::OriginalKept(_) => assert!(left.is_empty(), "{left:?}"),
        }
        if let TranscodeVideoResult::Transcoded(_) = &result {
            std::fs::rename(staging.join("result.mkv"), self.result()).unwrap();
            assert_eq!(self.frames(&self.result()), self.frames(source));
        }
        Ok(result)
    }

    async fn converted(
        &self,
        source: &Path,
        target: QualityTarget,
        max_size_percent: Option<u32>,
    ) -> TranscodedVideo {
        match self.run(source, target, max_size_percent).await {
            TranscodeVideoResult::Transcoded(video) => video,
            TranscodeVideoResult::OriginalKept(kept) => unreachable!("kept: {}", kept.kept),
        }
    }

    async fn kept(
        &self,
        source: &Path,
        target: QualityTarget,
        max_size_percent: Option<u32>,
    ) -> KeptOriginal {
        match self.run(source, target, max_size_percent).await {
            TranscodeVideoResult::OriginalKept(kept) => kept,
            TranscodeVideoResult::Transcoded(video) => unreachable!("{:?}", video.quality),
        }
    }
}

const fn target(metric: QualityMetric, average: u8, on_conflict: OnConflict) -> QualityTarget {
    QualityTarget {
        metric,
        average,
        worst_scenes: None,
        on_conflict,
    }
}

const LARGE_CLIP: [&str; 6] = [
    "-f",
    "lavfi",
    "-i",
    "testsrc2=size=320x180:rate=25:duration=6,noise=alls=12:allf=t",
    "-c:v",
    "ffv1",
];

#[tokio::test]
async fn the_new_file_has_the_wanted_score() {
    for (metric, average) in [(QualityMetric::Vmaf, 90), (QualityMetric::Xpsnr, 36)] {
        let Some(bench) = bench(metric) else { continue };
        let source = bench.source(&LARGE_CLIP);
        let wanted = target(metric, average, OnConflict::KeepOriginal);
        let video = bench.converted(&source, wanted, Some(100)).await;
        let quality = video.quality.unwrap();
        assert_eq!(quality.samples, None, "a short video is used whole");
        let used = quality.encodes.last().unwrap();
        let tried = |setting| quality.tries.iter().find(|t| t.setting == setting);
        let chosen = tried(used.setting).unwrap();
        assert!(chosen.average.0 >= u32::from(average) * 100, "{quality:?}");
        let next = tried(used.setting + 1).unwrap();
        assert!(next.average.0 < u32::from(average) * 100, "{quality:?}");
        // The whole video was the sample, so both scores are about the same.
        let scores = used.scores.unwrap();
        assert!(scores.average.0.abs_diff(chosen.average.0) <= 10);
        assert!(scores.worst_scenes <= scores.average);
        assert_eq!(used.size_bytes, video.output.size_bytes);
        assert_eq!(quality.model.is_some(), metric == QualityMetric::Vmaf);
    }
}

/// `FFmpeg` turns the pictures of a file that states a rotation, so the encode is as wide as the file is
/// high.
#[tokio::test]
async fn a_turned_video_gets_the_scores_of_an_upright_one() {
    let Some(bench) = bench(QualityMetric::Xpsnr) else {
        return;
    };
    let wanted = target(QualityMetric::Xpsnr, 36, OnConflict::KeepOriginal);
    let clip = "testsrc2=size=200x640:rate=25:duration=2,noise=alls=12:allf=t,format=yuv420p10le";
    let source = bench.source(&["-f", "lavfi", "-i", clip, "-c:v", "ffv1"]);
    let upright = bench.converted(&source, wanted, None).await;
    let [first, second] = ["upright.mkv", "lying.mkv"].map(|name| bench.folder.path().join(name));
    std::fs::rename(&source, &first).unwrap();
    let input = ["-i", first.to_str().unwrap()];
    let source = bench.source(&[&input[..], &["-vf", "transpose=clock", "-c:v", "ffv1"]].concat());
    std::fs::rename(&source, &second).unwrap();
    let input = ["-display_rotation", "90", "-i", second.to_str().unwrap()];
    let source = bench.source(&[&input[..], &["-c", "copy"]].concat());

    let turned = bench.converted(&source, wanted, None).await;

    assert_eq!(bench.difference(&first, &source), 0);
    // Its pictures stand upright and differ only by the loss of the encode.
    assert!(bench.difference(&first, &bench.result()) < 40);
    let scores = |video: &TranscodedVideo| {
        let quality = video.quality.as_ref().unwrap();
        let used = quality.encodes.last().unwrap();
        (used.setting, used.scores.unwrap().average)
    };
    assert_eq!(scores(&turned), scores(&upright));
}

#[tokio::test]
async fn a_long_video_is_searched_with_samples() {
    let Some(bench) = bench(QualityMetric::Vmaf) else {
        return;
    };
    let source = bench.source(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=10:duration=200,noise=alls=12:allf=t",
        "-f",
        "lavfi",
        "-i",
        "sine=duration=230",
        "-c:v",
        "libx264",
        "-crf",
        "8",
        "-c:a",
        "flac",
    ]);
    let wanted = target(QualityMetric::Vmaf, 90, OnConflict::KeepOriginal);
    let video = bench.converted(&source, wanted, None).await;
    let quality = video.quality.unwrap();
    let samples = quality.samples.unwrap();
    assert_eq!(samples.positions_ms.len(), 20);
    // The longer sound does not move the samples past the end of the video.
    assert_eq!(samples.positions_ms[19], 193_000);
    let used = quality.encodes.last().unwrap();
    let chosen = quality.tries.iter().find(|t| t.setting == used.setting);
    let estimate = chosen.unwrap().estimated_bytes;
    let off = estimate.abs_diff(used.size_bytes) * 100 / used.size_bytes;
    assert!(off <= 15, "estimated {estimate}, got {}", used.size_bytes);
}

#[tokio::test]
async fn a_video_with_a_changing_frame_rate_keeps_every_frame() {
    let Some(bench) = bench(QualityMetric::Vmaf) else {
        return;
    };
    let source = bench.source(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=24:duration=2",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=60:duration=2",
        "-filter_complex",
        "[0:v]settb=1/1000[a];[1:v]settb=1/1000[b];[a][b]concat=n=2,settb=1/1000[v]",
        "-map",
        "[v]",
        "-fps_mode",
        "passthrough",
        "-enc_time_base",
        "1:1000",
        "-c:v",
        "libx264",
        "-qp",
        "4",
    ]);
    assert_eq!(bench.frames(&source), 168);
    let wanted = target(QualityMetric::Vmaf, 85, OnConflict::KeepOriginal);
    bench.converted(&source, wanted, None).await;
}

/// Converts a video of which only the second half states its colours. `FFmpeg` sets up its filters
/// again at such a change, unless it is told not to.
async fn compare_changing(filters: &str) {
    for (metric, goal) in [(QualityMetric::Vmaf, 95), (QualityMetric::Xpsnr, 38)] {
        let Some(bench) = bench(metric) else {
            continue;
        };
        let source = bench.changing(
            ["unknown", "bt709"].map(|colour| part("320x240", colour)),
            filters,
        );
        assert_eq!(bench.frames(&source), 200);
        let wanted = target(metric, goal, OnConflict::KeepOriginal);
        let video = bench.converted(&source, wanted, None).await;
        let quality = video.quality.unwrap();
        let used = quality.encodes.last().unwrap();
        let scores = used.scores.unwrap();
        // The try encoded the whole video with the same setting.
        let tried = quality.tries.iter().find(|t| t.setting == used.setting);
        let off = tried.unwrap().average.0.abs_diff(scores.average.0);
        assert!(off <= 100, "{metric:?}: {tried:?}, then {scores:?}");
        // One of two halves that are compared wrongly shows in the worst scenes.
        assert!(
            scores.worst_scenes.0 + 400 >= scores.average.0,
            "{metric:?}: {scores:?}"
        );
        // The new video has the colour tags of the first half. Nobody can tell which colours an
        // untagged picture has, so it must not be converted.
        let error = bench.difference(&source, &bench.result());
        assert!(error < 40, "{metric:?}: mean square error {error}");
    }
}

const PROGRESSIVE: &str = "fps=25";
const INTERLACED: &str = "tinterlace=interleave_top,setfield=tff";

#[tokio::test]
async fn a_video_that_states_its_colours_late_keeps_them() {
    compare_changing(PROGRESSIVE).await;
}

#[tokio::test]
async fn an_interlaced_video_that_states_its_colours_late_keeps_them() {
    compare_changing(INTERLACED).await;
}

#[tokio::test]
async fn a_video_that_is_turned_from_the_start_is_converted_turned() {
    let Some(bench) = bench(QualityMetric::Vmaf) else {
        return;
    };
    let turned = Part {
        turned: true,
        ..part("320x240", "bt709")
    };
    let source = bench.changing([turned, turned], PROGRESSIVE);
    let wanted = target(QualityMetric::Vmaf, 95, OnConflict::KeepOriginal);
    bench.converted(&source, wanted, None).await;
    let error = bench.difference(&source, &bench.result());
    assert!(error < 40, "mean square error {error}");
}

#[tokio::test]
async fn a_video_whose_picture_changes_is_refused() {
    let metrics = [QualityMetric::Vmaf, QualityMetric::Xpsnr];
    let Some(bench) = metrics.into_iter().find_map(bench) else {
        return;
    };
    let metric = bench.metric;
    let first = part("320x240", "bt709");
    let full = Part {
        range: "pc",
        ..first
    };
    for (first, second, reason) in [
        (first, part("480x360", "bt709"), "from 320x240 to 480x360"),
        (first, part("320x240", "smpte170m"), "colour standard"),
        (full, first, "full range"),
        (first, part("240x180", "bt709"), "from 320x240 to 240x180"),
        (
            first,
            Part {
                pixel_format: "yuv420p10le",
                ..first
            },
            "pixel format",
        ),
        (
            first,
            Part {
                matrix: "bt2020nc",
                ..first
            },
            "wide colours",
        ),
        (
            first,
            Part {
                turned: true,
                ..first
            },
            "rotation changes partway",
        ),
    ] {
        let source = bench.changing([first, second], PROGRESSIVE);
        let wanted = target(metric, 30, OnConflict::KeepOriginal);
        let refused = bench.try_run(&source, wanted, None).await.unwrap_err();
        assert!(refused.to_string().contains(reason), "{refused}");
    }
}

/// JPEG states a rotation in the Exif data of each picture.
#[tokio::test]
async fn a_jpeg_video_whose_rotation_changes_is_refused() {
    const TURNED: &[u8] = b"\xff\xd8\xff\xe1\0\x22Exif\0\0MM\0*\0\0\0\x08\
        \0\x01\x01\x12\0\x03\0\0\0\x01\0\x03\0\0\0\0\0\0";
    let metrics = [QualityMetric::Vmaf, QualityMetric::Xpsnr];
    let Some(bench) = metrics.into_iter().find_map(bench) else {
        return;
    };
    let source = bench.source(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=25:duration=2",
        "-c:v",
        "mjpeg",
        "-f",
        "mjpeg",
    ]);
    let upright = std::fs::read(&source).unwrap();
    let mut joined = upright.clone();
    for (index, byte) in upright.iter().enumerate() {
        if upright[index..].starts_with(b"\xff\xd8") {
            joined.extend(TURNED);
        } else if index == 0 || !upright[index - 1..].starts_with(b"\xff\xd8") {
            joined.push(*byte);
        }
    }
    let file = bench.folder.path().join("joined.mjpeg");
    std::fs::write(&file, joined).unwrap();
    let source = bench.source(&["-r", "25", "-i", file.to_str().unwrap(), "-c", "copy"]);
    assert_eq!(bench.frames(&source), 100);
    let wanted = target(bench.metric, 30, OnConflict::KeepOriginal);
    let refused = bench.try_run(&source, wanted, None).await.unwrap_err();
    assert!(refused.to_string().contains("rotation"), "{refused}");
}

#[tokio::test]
async fn target_and_limit_that_exclude_each_other_follow_the_conflict_rule() {
    let Some(bench) = bench(QualityMetric::Vmaf) else {
        return;
    };
    let source = bench.source(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=4,noise=alls=12:allf=t",
        "-c:v",
        "libx264",
        "-crf",
        "30",
    ]);
    let wanted = |on_conflict| target(QualityMetric::Vmaf, 95, on_conflict);
    let kept = bench
        .kept(&source, wanted(OnConflict::KeepOriginal), Some(40))
        .await;
    assert!(
        matches!(kept.kept, OriginalKeptReason::EstimateOverSizeLimit(_)),
        "{}",
        kept.kept
    );
    assert!(kept.quality.unwrap().encodes.is_empty());

    let larger = bench
        .converted(&source, wanted(OnConflict::FavorQuality), Some(40))
        .await;
    assert!(larger.output.size_bytes * 100 > larger.input_pre.size_bytes * 40);

    let smaller = bench
        .converted(&source, wanted(OnConflict::FavorSize), Some(40))
        .await;
    assert!(smaller.output.size_bytes * 100 <= smaller.input_pre.size_bytes * 40);
    let scores = smaller.quality.unwrap().encodes.last().unwrap().scores;
    assert!(scores.unwrap().average.0 < 9500);
}
