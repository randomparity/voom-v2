//! Pictures of a film out of 29.97 frames per second, with a real ffmpeg (ADR 0191).

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "conformance tests use unwrap/expect for assertion plumbing"
)]
#![expect(clippy::print_stderr, reason = "a skipped test says why")]

use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use voom_core::{DeinterlaceMode, OnConflict, QualityMetric, QualityTarget};
use voom_ffmpeg_worker::{
    DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, TranscodeVideoError, handle_transcode_video,
    handler::{handle_check_finished_file, handle_score_quality, handle_take_pictures},
    preflight_from_process_env,
};
use voom_worker_protocol::{
    CheckFinishedFileRequest, JpegPicture, OriginalKeptReason, PictureChanges, ScoreQualityRequest,
    TakePicturesRequest, TranscodeVideoExpectedFacts, TranscodeVideoInput, TranscodeVideoOutput,
    TranscodeVideoProfile, TranscodeVideoRequest, TranscodeVideoResult,
    VerifyArtifactExpectedFacts,
};

/// 24 seconds of film in 29.97 frames per second.
const FILM: &str = "testsrc2=size=320x240:rate=24000/1001:duration=24,scroll=h=0.01,\
                    telecine=pattern=23,setfield=tff,format=yuv420p";
/// A video camera takes a new picture for every field.
const VIDEO: &str = "testsrc2=size=320x240:rate=60000/1001:duration=24,scroll=h=0.002,\
                     tinterlace=mode=interleave_top,setfield=tff,format=yuv420p";
/// Picture `n` of the film has the brightness `16 + n * 9 % 200`.
const COUNTED: &str = "color=gray:size=320x240:rate=24000/1001:duration=24,format=yuv420p,\
                       geq=lum='16+mod(N*9\\,200)':cb=128:cr=128,telecine=pattern=23,setfield=tff";
const REBUILT: PictureChanges = PictureChanges {
    deinterlace: DeinterlaceMode::Film,
    new_size: None,
};

struct Bench {
    folder: tempfile::TempDir,
    config: FfmpegConfig,
    can_score: bool,
}

fn bench() -> Bench {
    let preflight = preflight_from_process_env().expect("ffmpeg preflight");
    Bench {
        folder: tempfile::tempdir().unwrap(),
        can_score: preflight.quality_metrics.contains(&QualityMetric::Vmaf),
        config: FfmpegConfig::new(
            preflight.ffmpeg_path,
            preflight.ffprobe_path,
            preflight.ffmpeg_version,
            DEFAULT_PROCESS_TIMEOUT,
        )
        .with_missing_film_filters(preflight.missing_film_filters)
        .with_scorers(preflight.scorers)
        .with_scoring_threads(4),
    }
}

fn facts(path: &Path) -> VerifyArtifactExpectedFacts {
    let bytes = std::fs::read(path).unwrap();
    VerifyArtifactExpectedFacts {
        size_bytes: bytes.len() as u64,
        content_hash: format!("blake3:{}", blake3::hash(&bytes).to_hex()),
        modified_at: None,
        local_file_key: None,
    }
}

impl Bench {
    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).display().to_string()
    }

    fn ffmpeg(&self, args: &[&str]) {
        let status = Command::new(&self.config.ffmpeg_path)
            .current_dir(self.folder.path())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// With a tone that is as long as the video.
    fn source(&self, video: &str, name: &str) {
        let interlaced = ["-flags", "+ildct+ilme", "-g", "15"];
        let input = ["-f", "lavfi", "-i", video];
        let tone = ["-f", "lavfi", "-i", "sine=duration=24", "-c:a", "ac3"];
        let codec = ["-c:v", "libx264", "-crf", "12", "-preset", "veryfast"];
        self.ffmpeg(&[&input[..], &tone, &codec, &interlaced, &[name]].concat());
    }

    fn probe(&self, name: &str, entries: &str) -> String {
        let output = Command::new(&self.config.ffprobe_path)
            .args(["-v", "error", "-select_streams", "v:0", "-count_packets"])
            .args(["-show_entries", entries, "-of", "csv=p=0"])
            .arg(self.path(name))
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// The times of all pictures in milliseconds.
    fn times(&self, name: &str) -> Vec<f64> {
        let mut times: Vec<f64> = self
            .probe(name, "packet=pts_time")
            .lines()
            .map(|time| time.trim_end_matches(',').parse::<f64>().unwrap() * 1000.0)
            .collect();
        times.sort_by(f64::total_cmp);
        times
    }

    async fn convert(
        &self,
        target: Option<u8>,
    ) -> Result<TranscodeVideoResult, TranscodeVideoError> {
        let expected = facts(&self.path("old.mkv"));
        let request = TranscodeVideoRequest {
            input: TranscodeVideoInput {
                path: self.text("old.mkv"),
                expected: TranscodeVideoExpectedFacts {
                    size_bytes: expected.size_bytes,
                    content_hash: expected.content_hash,
                    modified_at: None,
                    local_file_key: None,
                },
                video_codec: None,
                video_pixel_format: None,
            },
            output: TranscodeVideoOutput {
                staging_root: self.folder.path().display().to_string(),
                path: self.text("new.mkv"),
                container: "mkv".to_owned(),
                video_codec: "hevc".to_owned(),
                overwrite: false,
            },
            profile: TranscodeVideoProfile {
                crf: target.is_none().then_some(8),
                preset: Some("ultrafast".to_owned()),
                deinterlace: DeinterlaceMode::Film,
                quality_target: target.map(|average| QualityTarget {
                    metric: QualityMetric::Vmaf,
                    average,
                    worst_scenes: None,
                    on_conflict: OnConflict::KeepOriginal,
                }),
                ..TranscodeVideoProfile::default_hevc()
            },
            hardware_assignment: None,
            copy_video: false,
            keep_every_frame: false,
            tag: None,
        };
        handle_transcode_video(&request, &self.config).await
    }

    async fn problems(&self, film_rebuilt: bool) -> Vec<String> {
        let request = CheckFinishedFileRequest {
            finished_path: self.text("new.mkv"),
            original_path: self.text("old.mkv"),
            original_expected: facts(&self.path("old.mkv")),
            film_rebuilt,
        };
        let result = handle_check_finished_file(&request, &self.config).await;
        result.unwrap().problems
    }

    /// The average brightness, as the video states it. A JPEG uses all 256 values.
    fn brightness(&self, picture: &JpegPicture) -> f64 {
        let path = self.path("picture.jpg");
        std::fs::write(&path, STANDARD.decode(picture.base64()).unwrap()).unwrap();
        let output = Command::new(&self.config.ffmpeg_path)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args(["-vf", "extractplanes=y", "-f", "rawvideo", "-"])
            .output()
            .unwrap();
        let sum: u32 = output.stdout.iter().copied().map(u32::from).sum();
        let average = f64::from(sum) / f64::from(u32::try_from(output.stdout.len()).unwrap());
        16.0 + average * 219.0 / 255.0
    }
}

/// 24 seconds of film have 575 pictures.
fn assert_is_the_film(bench: &Bench) {
    let times = bench.times("new.mkv");
    assert!(times.len().abs_diff(575) <= 1, "{}", times.len());
    for (index, time) in times.iter().enumerate() {
        let wanted = f64::from(u32::try_from(index).unwrap()) * 1001.0 / 24.0;
        assert!((time - times[0] - wanted).abs() < 2.0, "{index}: {time}");
    }
}

#[tokio::test]
async fn film_gets_its_own_pictures_back() {
    let bench = bench();
    bench.source(FILM, "old.mkv");

    let TranscodeVideoResult::Transcoded(video) = bench.convert(None).await.unwrap() else {
        unreachable!("the original was kept");
    };

    assert!(video.film.unwrap().is_film());
    assert_is_the_film(&bench);
    assert_eq!(bench.problems(true).await, [""; 0]);
    let missing = bench.problems(false).await;
    assert!(
        missing[0].contains("video frames are missing"),
        "{missing:?}"
    );
}

#[tokio::test]
async fn a_rebuilt_film_is_compared_with_the_rebuilt_original() {
    let bench = bench();
    if !bench.can_score {
        eprintln!("SKIP: this ffmpeg cannot measure VMAF");
        return;
    }
    bench.source(FILM, "old.mkv");

    let TranscodeVideoResult::Transcoded(video) = bench.convert(Some(92)).await.unwrap() else {
        unreachable!("the original was kept");
    };

    assert_is_the_film(&bench);
    let quality = video.quality.unwrap();
    let used = quality.encodes.last().unwrap().scores.unwrap();
    let request = |changes| ScoreQualityRequest {
        converted_path: bench.text("new.mkv"),
        converted_expected: facts(&bench.path("new.mkv")),
        original_path: bench.text("old.mkv"),
        original_expected: facts(&bench.path("old.mkv")),
        scorers: vec!["vmaf".to_owned()],
        changes,
    };
    let scored = handle_score_quality(&request(REBUILT), &bench.config).await;
    let average = scored.unwrap().scores[0].values["average"].0;
    assert!(
        average.abs_diff(i64::from(used.average.0)) < 100,
        "{average} {used:?}"
    );
    let error = handle_score_quality(&request(PictureChanges::default()), &bench.config).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("compared by their position"), "{error}");
}

/// Every picture must be there once, wherever the video starts and however the file counts time.
#[tokio::test]
async fn no_picture_is_lost_or_repeated() {
    let bench = bench();
    bench.source(COUNTED, "film.mkv");
    for start_ms in [0, 8, 17, 25, 59, 700] {
        let start = format!("{start_ms}ms");
        let late = ["-itsoffset", &start, "-i", "film.mkv", "-i", "film.mkv"];
        let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy", "old.mkv"];
        bench.ffmpeg(&[&late[..], &maps].concat());
        assert_every_picture(&bench, &start).await;
    }
    // AVI counts time in frames. The worker goes by the content of the file.
    let avi = [
        "-i",
        "film.mkv",
        "-map",
        "0:v",
        "-c:v",
        "mpeg2video",
        "-q:v",
        "2",
        "-bf",
        "0",
    ];
    let interlaced = ["-flags", "+ildct+ilme", "-f", "avi", "old.mkv"];
    bench.ffmpeg(&[&avi[..], &interlaced].concat());
    assert_every_picture(&bench, "avi").await;
}

async fn assert_every_picture(bench: &Bench, case: &str) {
    let result = bench.convert(None).await.unwrap();
    assert!(matches!(result, TranscodeVideoResult::Transcoded(_)));
    assert_eq!(bench.problems(true).await, [""; 0], "{case}");
    // Some versions of FFmpeg move the start of the test file, so it is read and not assumed.
    let decoded = bench.probe("old.mkv", "frame=best_effort_timestamp_time");
    let first = decoded.lines().next().unwrap().trim_end_matches(',');
    let start = first.parse::<f64>().unwrap() * 1000.0;
    let times = bench.times("new.mkv");
    assert!(
        (times[0] - start).abs() < 22.0,
        "{case}: {start} {}",
        times[0]
    );
    for pair in times.windows(2) {
        assert!((pair[1] - pair[0] - 41.7).abs() < 1.5, "{case}: {pair:?}");
    }
    let brightness = "signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-";
    let output = Command::new(&bench.config.ffmpeg_path)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(bench.path("new.mkv"))
        .args(["-vf", brightness, "-f", "null", "-"])
        .output()
        .unwrap();
    let printed = String::from_utf8(output.stdout).unwrap();
    let found = printed.lines().filter_map(|line| line.split_once("YAVG="));
    let found: Vec<f64> = found.map(|(_, value)| value.parse().unwrap()).collect();
    assert!(found.len().abs_diff(576) <= 1, "{}", found.len());
    for (number, found) in (0u32..).zip(found) {
        let expected = f64::from(16 + number * 9 % 200);
        assert!(
            (found - expected).abs() < 3.0,
            "{case}: picture {number} has {found} instead of {expected}"
        );
    }
    std::fs::remove_file(bench.path("new.mkv")).unwrap();
}

/// A part that is stored with 24 frames per second must not become shorter.
#[tokio::test]
async fn film_that_is_partly_stored_as_24_frames_keeps_its_length() {
    let bench = bench();
    let half = |filters: &str| {
        format!(
            "testsrc2=size=320x240:rate=24000/1001:duration=12,scroll=h=0.01{filters},\
             format=yuv420p"
        )
    };
    bench.source(&half(",telecine=pattern=23,setfield=tff"), "a.mkv");
    bench.source(&half(""), "b.mkv");
    std::fs::write(bench.path("list.txt"), "file a.mkv\nfile b.mkv\n").unwrap();
    let list = [
        "-f", "concat", "-i", "list.txt", "-map", "0:v", "-c", "copy",
    ];
    bench.ffmpeg(&[&list[..], &["old.mkv"]].concat());
    // Both parts have the tone of 24 seconds, which is not copied.
    let before = bench.times("old.mkv").len();
    assert!(before.abs_diff(360 + 288) <= 3, "{before}");

    let result = bench.convert(None).await.unwrap();

    assert!(matches!(result, TranscodeVideoResult::Transcoded(_)));
    let (old, new) = (bench.times("old.mkv"), bench.times("new.mkv"));
    let length = |times: &[f64]| times.last().unwrap() - times[0];
    assert!((length(&old) - length(&new)).abs() < 100.0);
}

#[tokio::test]
async fn video_that_is_not_film_keeps_its_original() {
    let bench = bench();
    bench.source(VIDEO, "old.mkv");

    let TranscodeVideoResult::OriginalKept(kept) = bench.convert(None).await.unwrap() else {
        unreachable!("video was converted as film");
    };

    let OriginalKeptReason::NotFilm(found) = kept.kept else {
        unreachable!("{}", kept.kept);
    };
    assert!(found.moving_groups > 100, "{found:?}");
    assert!(!bench.path("new.mkv").exists());
}

/// Both pictures of a pair show the same moment, also after a seek into a group of five.
#[tokio::test]
async fn pictures_of_a_film_belong_together() {
    let bench = bench();
    bench.source(COUNTED, "old.mkv");
    let result = bench.convert(None).await.unwrap();
    assert!(matches!(result, TranscodeVideoResult::Transcoded(_)));

    for at_ms in [2000, 17_100, 18_230, 19_360, 20_490] {
        let request = TakePicturesRequest {
            converted_path: bench.text("new.mkv"),
            original_path: bench.text("old.mkv"),
            changes: REBUILT,
            at_ms,
        };
        let pictures = handle_take_pictures(&request, &bench.config).await.unwrap();
        let number = u32::try_from(at_ms * 24 / 1001).unwrap();
        let expected = f64::from(16 + number * 9 % 200);
        for picture in [&pictures.converted, &pictures.original] {
            let found = bench.brightness(picture);
            assert!(
                (found - expected).abs() < 4.0,
                "{at_ms}: {found} {expected}"
            );
        }
    }
}

/// In a part that is not film, the frame that is left out depends on where the groups of five begin.
/// After a seek they must begin where they did in the conversion.
#[tokio::test]
async fn pictures_of_a_part_that_is_not_film_belong_together() {
    let bench = bench();
    let video = "color=gray:size=320x240:rate=30000/1001:duration=5,format=yuv420p,\
                 geq=lum='16+mod(N*9\\,200)':cb=128:cr=128,setfield=tff";
    let source = format!("{COUNTED}[film];{video}[video];[film][video]concat");
    bench.source(&source, "old.mkv");
    let result = bench.convert(None).await.unwrap();
    assert!(matches!(result, TranscodeVideoResult::Transcoded(_)));

    for at_ms in (24_500..28_000).step_by(420) {
        let request = TakePicturesRequest {
            converted_path: bench.text("new.mkv"),
            original_path: bench.text("old.mkv"),
            changes: REBUILT,
            at_ms,
        };
        let pictures = handle_take_pictures(&request, &bench.config).await.unwrap();
        let [new, old] =
            [&pictures.converted, &pictures.original].map(|picture| bench.brightness(picture));
        assert!((new - old).abs() < 4.0, "{at_ms}: {new} {old}");
    }
}

#[tokio::test]
async fn a_worker_without_a_filter_names_it() {
    let bench = bench();
    bench.source(FILM, "old.mkv");
    let bench = Bench {
        config: bench.config.with_missing_film_filters(vec!["decimate"]),
        ..bench
    };
    let error = bench.convert(None).await.unwrap_err().to_string();
    assert!(error.contains("no `decimate` filter"), "{error}");
}
