use std::os::unix::process::ExitStatusExt as _;
use std::process::ExitStatus;

use super::*;

fn lines(text: &str) -> impl Iterator<Item = Result<String, String>> {
    text.lines().map(|line| Ok(line.to_owned()))
}

#[test]
fn vmaf_scores_come_from_their_own_column() {
    let log = "Frame,integer_motion,vmaf,\n0,1.5,97.25,\n1,2.5,88.5,\n";
    assert_eq!(vmaf_scores(lines(log)).unwrap(), [97.25, 88.5]);
    for broken in [
        "",
        "Frame,psnr,\n0,1,\n",
        "Frame,vmaf,\n0,\n",
        "Frame,vmaf,\n0,nan,\n",
    ] {
        assert!(vmaf_scores(lines(broken)).is_err(), "{broken:?}");
    }
}

#[test]
fn xpsnr_scores_are_those_of_the_brightness_from_zero_to_sixty() {
    let log = "n:    1  XPSNR y: 41.5000  XPSNR u: 50.0  XPSNR v: inf\n\
               n:    2  XPSNR y: inf  XPSNR u: 1.0  XPSNR v: 1.0\n\
               n:    3  XPSNR y: 96.2466  XPSNR u: 1.0  XPSNR v: 1.0\n\
               n:    4  XPSNR y: -6.1854  XPSNR u: 1.0  XPSNR v: 1.0\n\
               \n\
               XPSNR average, 3 frames  y: 39.9860  u: 41.8310  v: 42.7738\n";
    assert_eq!(
        xpsnr_scores(lines(log), 0.0).unwrap(),
        [41.5, 60.0, 60.0, 0.0]
    );
    assert!(xpsnr_scores(lines("n: 1 XPSNR y: nan\n"), 0.0).is_err());
    assert!(xpsnr_scores(lines("n: 1 XPSNR u: 3\n"), 0.0).is_err());
}

fn log(new: usize, old: usize) -> Output {
    let stderr = format!(
        "[in#0/matroska,webm @ 0x1]   Input stream #0:0 (video): 9 packets read (233462 bytes); \
         {new} frames decoded; 0 decode errors; \n\
         [in#1/matroska,webm @ 0x1]   Input stream #1:0 (audio): 9 packets read (1 bytes); \
         777 frames decoded; 0 decode errors; \n\
         \x20 Input stream #1:2 (video): 100 packets read (863112 bytes); {old} frames decoded; \n"
    );
    Output {
        status: ExitStatus::from_raw(0),
        stdout: Vec::new(),
        stderr: stderr.into_bytes(),
    }
}

#[test]
fn both_videos_must_have_the_same_number_of_frames() {
    assert!(check_frames(&log(96, 96), 96, 1, false, false).is_ok());
    // A sample starts between two key frames, so more frames of the source are decoded.
    assert!(check_frames(&log(96, 130), 96, 1, false, false).is_ok());
    for (new, old, scored) in [(194, 336, 336), (100, 50, 100), (0, 0, 0), (96, 96, 95)] {
        assert!(
            check_frames(&log(new, old), scored, 1, false, false).is_err(),
            "{new} {old}"
        );
    }
    let silent = Output {
        stderr: Vec::new(),
        ..log(1, 1)
    };
    assert!(check_frames(&silent, 1, 1, false, false).is_err());
}

#[test]
fn a_picture_that_changes_partway_is_refused_unless_only_its_colours_are_stated_late() {
    let unstated = "w: 1280 h: 720 fmt: 0 csp: unknown range: unknown";
    let sd = "w: 1280 h: 720 fmt: 0 csp: smpte170m range: tv";
    let hd = "w: 1280 h: 720 fmt: 0 csp: bt709 range: tv";
    let cases = [
        (vec![], None),
        (vec![(unstated, hd)], None),
        (vec![(unstated, hd), (unstated, sd)], Some("standard")),
        (vec![(hd, sd)], Some("standard")),
        (
            vec![(hd, "w: 1280 h: 720 fmt: 0 csp: unknown range: tv")],
            Some("standard"),
        ),
        (
            vec![(hd, "w: 1280 h: 720 fmt: 0 csp: bt709 range: pc")],
            Some("full range"),
        ),
        (
            vec![(unstated, "w: 1280 h: 720 fmt: 0 csp: bt2020nc range: tv")],
            Some("wide colours"),
        ),
        (
            vec![(unstated, "w: 1280 h: 720 fmt: 62 csp: unknown range: tv")],
            Some("pixel format"),
        ),
        // FFmpeg 6.1 names no colours.
        (
            vec![(unstated, "w: 1920 h: 1080 fmt: 0 pts_time: 4")],
            Some("from 1280x720 to 1920x1080"),
        ),
    ];
    for (changes, reason) in cases {
        let line = |(first, later)| {
            format!("[graph 0 input @ 0x1] filter context - {first}, incoming frame - {later}\n")
        };
        let output = Output {
            stderr: changes.into_iter().map(line).collect::<String>().into(),
            ..log(1, 1)
        };
        let refusal = check_picture(&output).err().map(|err| err.to_string());
        assert_eq!(refusal.is_some(), reason.is_some(), "{refusal:?}");
        let refusal = refusal.unwrap_or_default();
        assert!(refusal.contains(reason.unwrap_or("")), "{refusal}");
    }
}

#[test]
fn a_rotation_that_starts_ends_or_changes_is_found() {
    let turned = r#"{"side_data_list":[{"displaymatrix":"\n0: -65536 0 0\n"},{}]}"#;
    let mirrored = r#"{"side_data_list":[{"displaymatrix":"\n0: -65536 0 1\n"},{}]}"#;
    let (upright, plain) = (r#"{"side_data_list":[{}]}"#, "{}");
    for (frames, changes) in [
        (vec![], false),
        (vec![plain, upright], false),
        (vec![turned, turned], false),
        (vec![plain, plain, turned], true),
        (vec![turned, plain], true),
        (vec![turned, mirrored], true),
    ] {
        let list = format!(r#"{{"frames":[{}]}}"#, frames.join(","));
        assert_eq!(
            rotation_changes(list.as_bytes()).unwrap(),
            changes,
            "{list}"
        );
    }
    assert!(rotation_changes(b"").is_err());
    assert!(rotation_changes(b"{}").is_err());
}

#[test]
fn worst_scenes_are_the_score_that_95_percent_of_the_scenes_reach() {
    // 40 scenes of 4 seconds with 25 frames per second; three of them are poor.
    let mut scores = vec![95.0; 4000];
    scores[0..100].fill(50.0);
    scores[1000..1100].fill(60.0);
    scores[2000..2100].fill(70.0);
    let summary = summary(&scores, 160_000);
    assert_eq!(summary.worst_scenes, Score(7000));
    assert_eq!(summary.average, Score(9238));
}

#[test]
fn a_short_last_scene_and_a_short_video_do_not_count_wrongly() {
    let mut scores = vec![90.0; 250];
    scores[200..].fill(10.0);
    assert_eq!(summary(&scores, 10_000).worst_scenes, Score(9000));
    assert_eq!(summary(&[80.0, 90.0], 1000).worst_scenes, Score(8500));
}

#[test]
fn the_source_gets_the_filters_of_the_encode_and_both_the_same_format() {
    let scoring = Scoring {
        film: false,
        metric: QualityMetric::Vmaf,
        source_filters: Some("bwdif=mode=send_frame".to_owned()),
        pixel_format: "yuv420p10le".to_owned(),
        threads: 6,
        model: vmaf_model(3840, 1600),
    };
    assert_eq!(
        scoring.graph((3840, 1600), "x.scores"),
        "[0:v:0]settb=1/25,setpts=N,format=yuv420p10le[new];\
         [1:V:0]bwdif=mode=send_frame,settb=1/25,setpts=N,format=yuv420p10le[old];\
         [new][old]libvmaf=log_fmt=csv:log_path=x.scores:model=version=vmaf_4k_v0.6.1:n_threads=6"
    );
    assert_eq!(scoring.model_name().as_deref(), Some("vmaf_4k_v0.6.1"));
    let scoring = Scoring {
        film: false,
        metric: QualityMetric::Xpsnr,
        source_filters: None,
        ..scoring
    };
    assert_eq!(
        scoring.graph((3840, 1600), "x.scores"),
        "[0:v:0]settb=1/25,setpts=N,format=yuv420p10le[new];\
         [1:V:0]settb=1/25,setpts=N,format=yuv420p10le[old];\
         [old]pad=ceil(iw/64)*64:ih,copy[whole_old];[new]pad=ceil(iw/64)*64:ih,copy[whole_new];\
         [whole_old][whole_new]xpsnr=stats_file=x.scores"
    );
    let filter = xpsnr_filter("[a]", "[b]", "yuv420p", (720, 576), "x");
    assert_eq!(filter, "[a][b]xpsnr=stats_file=x");
    for (width, height, model) in [
        (1920, 1080, "vmaf_v0.6.1"),
        (1922, 800, "vmaf_4k_v0.6.1"),
        (1440, 1088, "vmaf_4k_v0.6.1"),
    ] {
        assert_eq!(vmaf_model(width, height), model);
    }
}

/// Scores with a stub that ends its first `failing` runs with `end`. Returns the result and how
/// each recorded run ended.
async fn scores_with_stub(
    end: &str,
    failing: usize,
) -> (
    Result<Vec<f64>, FfmpegError>,
    Vec<(Option<i32>, Option<i32>)>,
) {
    let folder = tempfile::tempdir().unwrap();
    let ffmpeg = folder.path().join("ffmpeg");
    let script = format!(
        "#!/bin/sh\n\
         echo run >> runs\n\
         if [ $(wc -l < runs) -le {failing} ]; then\n\
         printf 'Frame,vmaf,\\n0,1,\\n1,1,\\n2,1,\\n' > new.scores\n\
         {end}\n\
         fi\n\
         printf 'Frame,vmaf,\\n0,97.25,\\n1,88.5,\\n' > new.scores\n\
         echo 'Input stream #0:0 (video): 2 frames decoded; ' >&2\n\
         echo 'Input stream #1:0 (video): 2 frames decoded; ' >&2\n"
    );
    voom_test_support::executable::write_executable(&ffmpeg, script).unwrap();
    let (recorder, mut reports) = voom_worker_protocol::ToolRunRecorder::channel();
    let timeout = tokio::time::Duration::from_secs(30);
    let mut config = FfmpegConfig::new(ffmpeg, "ffprobe".into(), "test".to_owned(), timeout);
    config.tool_runs = recorder;
    let scoring = Scoring {
        film: false,
        metric: QualityMetric::Vmaf,
        source_filters: None,
        pixel_format: "yuv420p".to_owned(),
        threads: 4,
        model: vmaf_model(640, 480),
    };
    let encoded = folder.path().join("new.mkv");
    let result = scoring
        .run(&config, &encoded, Path::new("old.mkv"), &[])
        .await;
    let mut ends = Vec::new();
    while let Some(report) = reports.try_next() {
        if let voom_worker_protocol::ToolRunReport::Ended(end) = report {
            ends.push((end.exit_code, end.signal));
        }
    }
    (result, ends)
}

#[tokio::test]
async fn a_score_is_measured_once_more_after_a_crash() {
    let crash = "kill -SEGV $$";
    let (scores, ends) = scores_with_stub(crash, 1).await;
    assert_eq!(scores.unwrap(), [97.25, 88.5]);
    assert_eq!(ends, [(None, Some(11)), (Some(0), None)]);

    let (scores, ends) = scores_with_stub(crash, 2).await;
    assert!(matches!(scores, Err(FfmpegError::Crashed(_))), "{scores:?}");
    assert_eq!(ends, [(None, Some(11)); 2]);
}

#[tokio::test]
async fn a_score_that_fails_in_another_way_is_not_repeated() {
    let (scores, ends) = scores_with_stub("exit 1", 1).await;
    assert!(
        matches!(scores, Err(FfmpegError::FfmpegFailed(_))),
        "{scores:?}"
    );
    assert_eq!(ends, [(Some(1), None)]);
}

#[test]
fn the_pixels_added_for_xpsnr_do_not_raise_its_scores() {
    let gain = |width, format| (xpsnr_gain((width, 576), format) * 100.0).round();
    for (width, format, expected) in [
        (720, "yuv420p10le", 35.0),
        (720, "p010", 35.0),
        (1916, "yuv420p10le", 1.0),
        (1920, "yuv420p10le", 0.0),
        (720, "yuv420p", 0.0),
        (720, "nv12", 0.0),
    ] {
        assert!(
            (gain(width, format) - expected).abs() < 0.5,
            "{width} {format}"
        );
    }
    // The added pixels would make the first of these a large picture.
    for (size, rows, expected) in [
        ((2000, 1160), "crop=floor(iw/64)*64:ih:0:0,copy", 0.0),
        ((2000, 1152), "pad=ceil(iw/64)*64:ih,copy", 13.0),
        ((2100, 1160), "pad=ceil(iw/64)*64:ih,copy", 3.0),
    ] {
        let filter = xpsnr_filter("[a]", "[b]", "yuv420p10le", size, "x");
        assert!(filter.starts_with(&format!("[a]{rows}[whole_old];[b]{rows}[")));
        let gain = xpsnr_gain(size, "yuv420p10le") * 100.0;
        assert!((gain - expected).abs() < 0.5, "{size:?} {gain}");
    }
    let log = "n: 1 XPSNR y: 42.5 \nn: 2 XPSNR y: inf \n";
    assert_eq!(xpsnr_scores(lines(log), 0.5).unwrap(), [42.0, 60.0]);
}
