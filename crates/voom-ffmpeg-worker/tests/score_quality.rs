//! Scores real files with the installed `FFmpeg` (ADR 0189). A scorer that this build does not have
//! is a logged skip.

#![expect(
    clippy::unwrap_used,
    reason = "integration tests use unwrap for assertion plumbing"
)]
#![expect(clippy::print_stderr, reason = "a skipped test says why")]

use std::path::PathBuf;
use std::process::Command;

use voom_core::DeinterlaceMode;
use voom_ffmpeg_worker::handler::{TranscodeVideoError, handle_score_quality};
use voom_ffmpeg_worker::{
    BuiltInScorer, DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, available_scorers,
    preflight_from_process_env, preflight_with_paths,
};
use voom_worker_protocol::{
    Hundredths, PictureChanges, PictureSize, ScoreQualityRequest, ScoreQualityResult,
    ScorerDescription, ScorerResult, VerifyArtifactExpectedFacts, WeakScene, check_scores,
};

/// Two smooth skies of 4 seconds. The second one has the steps of a video with 8 bits, or a little
/// noise that hides them.
fn sky(second: &str) -> String {
    let part = |light: &str| {
        format!(
            "color=gray:size=640x360:rate=25,format=yuv420p10le,\
             geq=lum='{light}':cb=512:cr=512,loop=loop=-1:size=1,trim=end=4"
        )
    };
    format!("{}[a];{}[b];[a][b]concat", part(NOISE), part(second))
}
const NOISE: &str = "400+X/16+Y/40+8*random(1)";
const STEPS: &str = "4*floor(101+X/64+Y/160)";
const PLAIN: PictureChanges = PictureChanges {
    deinterlace: DeinterlaceMode::Off,
    new_size: None,
};

struct Bench {
    folder: tempfile::TempDir,
    config: FfmpegConfig,
    offered: Vec<ScorerDescription>,
}

/// `None` when this ffmpeg does not have all `scorers`.
fn bench(scorers: &[&str]) -> Option<Bench> {
    let preflight = preflight_from_process_env().unwrap();
    let offered: Vec<_> = preflight.scorers.iter().map(|s| s.description()).collect();
    for wanted in scorers {
        if !offered.iter().any(|scorer| scorer.name == *wanted) {
            eprintln!("SKIP: this ffmpeg has no scorer {wanted}");
            return None;
        }
    }
    let config = FfmpegConfig::new(
        preflight.ffmpeg_path,
        preflight.ffprobe_path,
        preflight.ffmpeg_version,
        DEFAULT_PROCESS_TIMEOUT,
    );
    Some(Bench {
        folder: tempfile::tempdir().unwrap(),
        config: config
            .with_scoring_threads(4)
            .with_deinterlace_filter(preflight.deinterlace_filter)
            .with_scorers(preflight.scorers),
        offered,
    })
}

impl Bench {
    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn ffmpeg(&self, args: &[&str], output: &str) {
        let status = Command::new(&self.config.ffmpeg_path)
            .current_dir(self.folder.path())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .args(["-c:v", "libx265", "-preset", "ultrafast"])
            .args(["-x265-params", "lossless=1:log-level=error"])
            .arg(output)
            .status()
            .unwrap();
        assert!(status.success());
    }

    async fn score(
        &self,
        scorers: &[&str],
        changes: PictureChanges,
    ) -> Result<Vec<ScorerResult>, TranscodeVideoError> {
        let result = self.answer(scorers, changes).await?;
        assert_eq!(result.not_scored, []);
        Ok(result.scores)
    }

    async fn answer(
        &self,
        scorers: &[&str],
        changes: PictureChanges,
    ) -> Result<ScoreQualityResult, TranscodeVideoError> {
        let text = |name| self.path(name).to_string_lossy().into_owned();
        let facts = || VerifyArtifactExpectedFacts {
            size_bytes: 1,
            content_hash: "compared by the agent".to_owned(),
            modified_at: None,
            local_file_key: None,
        };
        let wanted: Vec<_> = scorers.iter().map(|name| (*name).to_owned()).collect();
        let request = ScoreQualityRequest {
            converted_path: text("new.mkv"),
            converted_expected: facts(),
            original_path: text("old.mkv"),
            original_expected: facts(),
            scorers: wanted.clone(),
            changes,
        };
        let result = handle_score_quality(&request, &self.config).await?;
        assert_eq!(check_scores(&result, &wanted, &self.offered), Ok(()));
        Ok(result)
    }
}

fn value(scores: &[ScorerResult], scorer: &str, measure: &str) -> i64 {
    let scorer = scores.iter().find(|s| s.scorer == scorer).unwrap();
    scorer.values[measure].0
}

fn scenes<'a>(scores: &'a [ScorerResult], scorer: &str) -> &'a [WeakScene] {
    &scores
        .iter()
        .find(|s| s.scorer == scorer)
        .unwrap()
        .weakest_scenes
}

#[tokio::test]
async fn all_scorers_in_one_pass_find_the_scene_that_got_worse() {
    let names = ["vmaf", "banding", "xpsnr"];
    let Some(bench) = bench(&names) else { return };
    bench.ffmpeg(&["-f", "lavfi", "-i", &sky(NOISE)], "old.mkv");
    bench.ffmpeg(&["-f", "lavfi", "-i", &sky(STEPS)], "new.mkv");

    let scores = bench.score(&names, PLAIN).await.unwrap();

    eprintln!("{scores:#?}");
    let banding = |measure| value(&scores, "banding", measure);
    assert!(banding("added") > 50, "{scores:?}");
    assert_eq!(banding("added"), banding("new") - banding("original"));
    for name in names {
        let scenes = scenes(&scores, name);
        assert_eq!(scenes.len(), 2);
        // libvmaf compares every third frame.
        assert!((3900..=4000).contains(&scenes[0].start_ms), "{scenes:?}");
        assert!((3900..=4000).contains(&scenes[0].length_ms), "{scenes:?}");
    }
    let lossless = scenes(&scores, "xpsnr").last().unwrap();
    assert_eq!(lossless.value, Hundredths(6000));
    // Each scorer alone finds the same.
    for name in names {
        let alone = bench.score(&[name], PLAIN).await.unwrap();
        assert_eq!(alone.len(), 1);
        assert!(scores.contains(&alone[0]), "{alone:?}");
    }
}

#[tokio::test]
async fn a_destroyed_picture_gives_low_scores_and_no_error() {
    let names = ["vmaf", "banding", "xpsnr"];
    let Some(bench) = bench(&names) else { return };
    let source = "testsrc2=size=640x360:rate=25:duration=8,format=yuv420p10le";
    bench.ffmpeg(&["-f", "lavfi", "-i", source], "old.mkv");
    let white = "drawbox=color=white:t=fill:enable='between(n,99,101)'";
    bench.ffmpeg(&["-i", "old.mkv", "-vf", white], "new.mkv");

    let scores = bench.score(&names, PLAIN).await.unwrap();

    let lossless = 6000;
    assert!(value(&scores, "xpsnr", "average") < lossless, "{scores:?}");
    assert!(value(&scores, "vmaf", "worst_scenes") < 9900, "{scores:?}");
}

/// The filter reads wrong pixels when the rows have unused bytes at their end.
#[tokio::test]
async fn xpsnr_is_right_for_every_width() {
    let Some(bench) = bench(&["xpsnr"]) else {
        return;
    };
    let mut found = Vec::new();
    for width in [720, 704, 426] {
        let source = format!(
            "testsrc2=size=720x240:rate=25:duration=1,format=yuv420p10le,crop={width}:240:0:0"
        );
        bench.ffmpeg(&["-f", "lavfi", "-i", &source], "old.mkv");
        let noise = "geq=lum='lum(X,Y)+8*mod(X+Y,2)':cb='cb(X,Y)':cr='cr(X,Y)'";
        bench.ffmpeg(&["-i", "old.mkv", "-vf", noise], "new.mkv");
        let scores = bench.score(&["xpsnr"], PLAIN).await.unwrap();
        found.push((width, value(&scores, "xpsnr", "average")));
    }
    let values = found.iter().map(|(_, value)| *value);
    let (least, most) = (values.clone().min().unwrap(), values.max().unwrap());
    // Every pixel has the same error, so the width changes little.
    assert!(least > 3000 && most - least < 200, "{found:?}");
}

/// The filter measures pictures above 2048x1152 pixels in another way. This one is just below, and
/// would be above if pixels were added to its rows.
#[tokio::test]
async fn xpsnr_does_not_drop_just_below_its_limit_for_large_pictures() {
    let Some(bench) = bench(&["xpsnr"]) else {
        return;
    };
    let mut found = Vec::new();
    for width in [1984, 2000] {
        let source = format!(
            "testsrc2=size=2000x1160:rate=25:duration=0.4,noise=alls=12:allf=t,\
             format=yuv420p10le,crop={width}:1160:0:0"
        );
        bench.ffmpeg(&["-f", "lavfi", "-i", &source], "old.mkv");
        let noise = "noise=alls=8:allf=t:all_seed=1";
        bench.ffmpeg(&["-i", "old.mkv", "-vf", noise], "new.mkv");
        let scores = bench.score(&["xpsnr"], PLAIN).await.unwrap();
        found.push(value(&scores, "xpsnr", "average"));
    }
    assert!((3000..5900).contains(&found[0]), "{found:?}");
    assert!((found[0] - found[1]).abs() < 20, "{found:?}");
}

/// CAMBI refuses pictures as small as this.
#[tokio::test]
async fn a_scorer_that_fails_does_not_take_the_others_with_it() {
    let names = ["vmaf", "banding"];
    let Some(bench) = bench(&names) else { return };
    let source = "testsrc2=size=176x144:rate=25:duration=2,format=yuv420p10le";
    bench.ffmpeg(&["-f", "lavfi", "-i", source], "old.mkv");
    bench.ffmpeg(&["-i", "old.mkv"], "new.mkv");

    let result = bench.answer(&names, PLAIN).await.unwrap();

    assert_eq!(result.not_scored.len(), 1, "{result:?}");
    assert_eq!(result.not_scored[0].scorer, "banding");
    assert!(
        value(&result.scores, "vmaf", "average") > 9000,
        "{result:?}"
    );
    // Nothing is left to report when none of them works.
    assert!(bench.answer(&["banding"], PLAIN).await.is_err());
}

#[tokio::test]
async fn compares_with_an_original_that_was_changed_in_the_same_way() {
    let Some(bench) = bench(&["xpsnr"]) else {
        return;
    };
    let source = "testsrc2=size=640x360:rate=25:duration=4,format=yuv420p10le";
    let interlaced = "testsrc2=size=640x360:rate=50:duration=4,format=yuv420p10le,tinterlace=4,\
                      setfield=tff";
    let smaller = PictureChanges {
        deinterlace: DeinterlaceMode::Off,
        new_size: Some(PictureSize {
            width: 320,
            height: 180,
        }),
    };
    let deinterlaced = PictureChanges {
        deinterlace: DeinterlaceMode::Auto,
        new_size: None,
    };
    // The file says that the video is interlaced, but no frame does.
    let bwdif = "setfield=tff,bwdif=mode=send_frame:parity=auto:deint=interlaced";
    for (source, filter, changes) in [
        (source, "scale=320:180", smaller),
        (interlaced, bwdif, deinterlaced),
    ] {
        bench.ffmpeg(&["-f", "lavfi", "-i", source], "old.mkv");
        bench.ffmpeg(&["-i", "old.mkv", "-vf", filter], "new.mkv");
        let scores = bench.score(&["xpsnr"], changes).await.unwrap();
        assert!(value(&scores, "xpsnr", "average") > 5500, "{scores:?}");
    }
    // The deinterlaced file is not like the original as it is.
    let scores = bench.score(&["xpsnr"], PLAIN).await.unwrap();
    assert!(value(&scores, "xpsnr", "average") < 4500, "{scores:?}");
}

#[tokio::test]
async fn refuses_files_that_cannot_be_compared_picture_by_picture() {
    let Some(bench) = bench(&["xpsnr"]) else {
        return;
    };
    let source = "testsrc2=size=320x180:rate=25:duration=4,format=yuv420p10le";
    bench.ffmpeg(&["-f", "lavfi", "-i", source], "old.mkv");
    let hdr = "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc";
    let cases: [(&[&str], &str); 4] = [
        (&["-vf", "select='not(eq(n,50))'"], "converted video has 99"),
        (&["-vf", "scale=160:90"], "has 160x90 pixels, but 320x180"),
        (&["-vf", hdr, "-color_trc", "smpte2084"], "HDR"),
        (&["-frames:v", "50"], "converted video has 50"),
    ];
    for (args, expected) in cases {
        bench.ffmpeg(&[&["-i", "old.mkv"], args].concat(), "new.mkv");
        let error = bench.score(&["xpsnr"], PLAIN).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
    let unknown = bench.score(&["acme.faces"], PLAIN).await.unwrap_err();
    let unknown = unknown.to_string();
    assert!(unknown.contains("no scorer `acme.faces`"), "{unknown}");
}

#[test]
fn the_list_of_built_in_scorers_is_valid() {
    let all = available_scorers(&voom_core::QualityMetric::ALL, true);
    let all: Vec<_> = all.into_iter().map(BuiltInScorer::description).collect();
    assert_eq!(all.len(), 3);
    assert_eq!(ScorerDescription::check_list(&all), Ok(()));
}

/// The other scorers still work with an `FFmpeg` whose libvmaf cannot measure banding.
#[cfg(unix)]
#[test]
fn a_scorer_whose_test_fails_is_not_listed() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(bench) = bench(&["vmaf", "banding"]) else {
        return;
    };
    let old = bench.path("ffmpeg");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *cambi*) echo no cambi >&2; exit 1;; esac\nexec '{}' \"$@\"\n",
        bench.config.ffmpeg_path.display()
    );
    std::fs::write(&old, script).unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();

    let found = preflight_with_paths(&old, &bench.config.ffprobe_path).unwrap();

    let found: Vec<_> = found.scorers.iter().map(|s| s.description()).collect();
    let expected = bench.offered.iter().filter(|s| s.name != "banding");
    assert_eq!(found, expected.cloned().collect::<Vec<_>>());
}
