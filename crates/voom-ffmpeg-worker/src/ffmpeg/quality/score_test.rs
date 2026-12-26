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
fn xpsnr_scores_are_those_of_the_brightness_up_to_sixty() {
    let log = "n:    1  XPSNR y: 41.5000  XPSNR u: 50.0  XPSNR v: inf\n\
               n:    2  XPSNR y: inf  XPSNR u: 1.0  XPSNR v: 1.0\n\
               n:    3  XPSNR y: 96.2466  XPSNR u: 1.0  XPSNR v: 1.0\n\
               \n\
               XPSNR average, 3 frames  y: 39.9860  u: 41.8310  v: 42.7738\n";
    assert_eq!(xpsnr_scores(lines(log)).unwrap(), [41.5, 60.0, 60.0]);
    assert!(xpsnr_scores(lines("n: 1 XPSNR u: 3\n")).is_err());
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
    assert!(check_frames(&log(96, 96), 96).is_ok());
    // A sample starts between two key frames, so more frames of the source are decoded.
    assert!(check_frames(&log(96, 130), 96).is_ok());
    for (new, old, scored) in [(194, 336, 336), (100, 50, 100), (0, 0, 0), (96, 96, 95)] {
        assert!(check_frames(&log(new, old), scored).is_err(), "{new} {old}");
    }
    let silent = Output {
        stderr: Vec::new(),
        ..log(1, 1)
    };
    assert!(check_frames(&silent, 1).is_err());
}

#[test]
fn a_picture_that_changes_partway_is_refused_unless_only_its_colour_tags_do() {
    let refusal = |later: &str| {
        let line = "[graph 0 input from stream 1:0 @ 0x1] filter context - w: 1280 h: 720 fmt: 0 \
                    csp: unknown range: unknown, incoming frame - ";
        let output = Output {
            stderr: format!("{line}{later}\n").into_bytes(),
            ..log(1, 1)
        };
        check_picture(&output).err().map(|err| err.to_string())
    };
    assert_eq!(refusal("w: 1280 h: 720 fmt: 0 csp: bt709 range: tv"), None);
    for (later, reason) in [
        // FFmpeg 6.1 names no colours.
        (
            "w: 1920 h: 1080 fmt: 0 pts_time: 4",
            "from 1280x720 to 1920x1080",
        ),
        (
            "w: 1280 h: 720 fmt: 62 csp: unknown range: tv",
            "pixel format",
        ),
        (
            "w: 1280 h: 720 fmt: 0 csp: bt2020nc range: tv",
            "wide colours",
        ),
    ] {
        let refusal = refusal(later).unwrap();
        assert!(refusal.contains(reason), "{refusal}");
    }
    assert!(check_picture(&log(1, 1)).is_ok());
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
        metric: QualityMetric::Vmaf,
        source_filters: Some("bwdif=mode=send_frame".to_owned()),
        pixel_format: "yuv420p10le".to_owned(),
        threads: 6,
        model: vmaf_model(3840, 1600),
    };
    assert_eq!(
        scoring.graph("x.scores"),
        "[0:v:0]settb=1/25,setpts=N,format=yuv420p10le[new];\
         [1:V:0]bwdif=mode=send_frame,settb=1/25,setpts=N,format=yuv420p10le[old];\
         [new][old]libvmaf=log_fmt=csv:log_path=x.scores:model=version=vmaf_4k_v0.6.1:n_threads=6"
    );
    assert_eq!(scoring.model_name().as_deref(), Some("vmaf_4k_v0.6.1"));
    let scoring = Scoring {
        metric: QualityMetric::Xpsnr,
        source_filters: None,
        ..scoring
    };
    assert_eq!(
        scoring.graph("x.scores"),
        "[0:v:0]settb=1/25,setpts=N,format=yuv420p10le[new];\
         [1:V:0]settb=1/25,setpts=N,format=yuv420p10le[old];\
         [old][new]xpsnr=stats_file=x.scores"
    );
    for (width, height, model) in [
        (1920, 1080, "vmaf_v0.6.1"),
        (1922, 800, "vmaf_4k_v0.6.1"),
        (1440, 1088, "vmaf_4k_v0.6.1"),
    ] {
        assert_eq!(vmaf_model(width, height), model);
    }
}
