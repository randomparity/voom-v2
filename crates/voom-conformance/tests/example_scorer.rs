//! Runs the example scorer, and broken ones, through the checks for scorer authors.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests use unwrap for assertion plumbing"
)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;
use voom_conformance::Harness;
use voom_conformance::scorer_suite::{LONGEST_SILENCE, ScoredFiles, ScorerReport, run};
use voom_core::DeinterlaceMode;
use voom_core::LeaseId;
use voom_worker_protocol::{
    ClientHandle, HttpClient, Hundredths, OperationKind, OperationRequest, PictureChanges,
    PictureSize,
};

const PLAIN: PictureChanges = PictureChanges {
    deinterlace: DeinterlaceMode::Off,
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

/// The folder of the videos, and how long a scorer can be silent.
struct Bench(tempfile::TempDir, Duration);

impl Bench {
    /// With the original `old.mkv`: 9 seconds, the last 4 of them darker.
    fn new() -> Self {
        let bench = Self(tempfile::tempdir().unwrap(), LONGEST_SILENCE);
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
            .args(["-nostdin", "-y", "-v", "error"])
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
        run(&harness, &files, self.1).await.unwrap()
    }

    async fn example(&self, new: &str, changes: PictureChanges) -> ScorerReport {
        let script = example_folder().join("ssim_scorer.py");
        let report = self.check(&script, new, changes).await;
        assert!(report.checks.all_passed(), "{:#?}", report.checks.failed);
        report
    }

    /// Checks a scorer whose function `score` is `body`.
    async fn broken(&self, body: &str) -> Vec<String> {
        self.broken_with(&example_folder(), body).await
    }

    /// Checks a scorer that uses the `voom_worker.py` of `folder`.
    async fn broken_with(&self, folder: &Path, body: &str) -> Vec<String> {
        let script = self.path("broken.py");
        let example = json!(folder);
        let text = format!(
            "import sys, time\nsys.path.insert(0, {example})\nimport voom_worker\n\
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
        &[
            "-i",
            "old.mkv",
            "-vf",
            "boxblur=8:enable='lt(t,4)'",
            "-metadata",
            "title=Duration: 99:00:00.00",
            // A file without a length.
            "-live",
            "1",
        ],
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
        deinterlace: DeinterlaceMode::Auto,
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
async fn example_compares_a_rebuilt_film_with_its_own_pictures() {
    let bench = Bench::new();
    let film = "testsrc2=size=320x180:rate=24000/1001:duration=9,telecine=pattern=23,setfield=tff";
    bench.ffmpeg(
        &["-f", "lavfi", "-i", film, "-pix_fmt", "yuv420p"],
        "old.mkv",
    );
    let filter = "setpts=PTS-STARTPTS+0.008/TB,fps=30000/1001:round=down,\
                  fieldmatch=order=auto:combmatch=full,\
                  bwdif=mode=send_frame:parity=auto:deint=interlaced,decimate";
    bench.ffmpeg(&["-i", "old.mkv", "-vf", filter], "new.mkv");

    let changes = PictureChanges {
        deinterlace: DeinterlaceMode::Film,
        new_size: None,
    };
    let report = bench.example("new.mkv", changes).await;

    assert_eq!(values(&report), [Hundredths(10_000); 2]);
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
    let tool = "voom_worker.run_tool(['/bin/sh', '-c', 'exit 3'], print, print, print)";
    assert_eq!(
        bench.broken(&format!("{tool}; return result(50)")).await,
        scored
    );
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
async fn example_uses_the_real_times_of_the_pictures() {
    let bench = Bench::new();
    // Each picture of the last 4 seconds is shown for two seconds.
    let slow = "setpts='if(lt(N,125),N,125+50*(N-125))/25/TB'";
    bench.ffmpeg(
        &["-i", "old.mkv", "-vf", slow, "-fps_mode", "vfr"],
        "new.mkv",
    );

    let report = bench.example("new.mkv", PLAIN).await;

    let last = report.scores[0].weakest_scenes.iter();
    let last = last.map(|scene| scene.start_ms + scene.length_ms).max();
    let first = report.scores[0].weakest_scenes[0].length_ms;
    assert!(first >= 4000 && last > Some(10_000), "{first} {last:?}");
}

#[tokio::test]
async fn example_gives_the_negative_of_a_picture_no_points() {
    let bench = Bench::new();
    let board = "nullsrc=s=320x180:d=1,geq=lum='255*mod(X+Y,2)':cb=128:cr=128";
    bench.ffmpeg(&["-f", "lavfi", "-i", board], "old.mkv");
    bench.ffmpeg(&["-i", "old.mkv", "-vf", "negate"], "new.mkv");

    let report = bench.example("new.mkv", PLAIN).await;

    assert_eq!(values(&report), [Hundredths(0); 2]);
}

#[tokio::test]
async fn checks_find_long_silence() {
    let mut bench = Bench::new();
    bench.1 = Duration::from_millis(500);

    let failed = bench.broken("time.sleep(1); return result(1)").await;

    let expected = "scorer::scores_every_listed_scorer".to_owned();
    assert!(failed.contains(&expected), "{failed:?}");
}

#[tokio::test]
async fn example_is_not_silent_for_longer_than_the_agent_waits() {
    let mut bench = Bench::new();
    bench.1 = Duration::from_millis(1500);
    let sleep = tool("sleep");
    let tool = format!(
        "voom_worker.run_tool(['{}', '2.5'], lambda: progress('on'), print, print)",
        sleep.display()
    );

    let failed = bench.broken(&format!("{tool}; return result(1)")).await;

    assert_eq!(failed, [""; 0]);
}

#[test]
fn example_reads_all_lines_of_a_tool_that_has_ended() {
    let text = "import time, voom_worker as w\nw.PROGRESS_SECONDS = 0.2\n\
         w.OPEN_OUTPUT_SECONDS = 1\nlines = []\n\
         def slow(line):\n    time.sleep(0.01)\n    lines.append(line)\n\
         w.run_tool(['/bin/sh', '-c', 'i=0; while [ $i -lt 300 ]; do echo $i; i=$((i+1)); done'],\
         print, slow, print)\nassert len(lines) == 300, len(lines)\n";
    let output = Command::new(tool("python3"))
        .args(["-B", "-c", text])
        .env("PYTHONPATH", example_folder())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// A script that starts its tool without `exec` leaves it behind, with the output open.
#[cfg(unix)]
#[test]
fn example_does_not_wait_for_a_program_that_its_tool_left_behind() {
    let sleep = tool("sleep").display().to_string();
    for (script, progress, expected) in [
        (format!("{sleep} 50; true"), "stop", "Stopped"),
        (
            format!("{sleep} 50 & exit 0"),
            "print",
            "Failed: the tool ended, but",
        ),
    ] {
        let text = format!(
            "import voom_worker as w\nw.PROGRESS_SECONDS = 0.2\nw.OPEN_OUTPUT_SECONDS = 1\n\
             def stop():\n    raise w.Stopped\n\
             w.run_tool(['/bin/sh', '-c', {}], {progress}, print, print)\n",
            json!(script)
        );
        let begin = Instant::now();
        let output = Command::new(tool("python3"))
            .args(["-B", "-c", &text])
            .env("PYTHONPATH", example_folder())
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
        assert!(begin.elapsed() < Duration::from_secs(40), "{script}");
    }
}

#[tokio::test]
async fn checks_find_work_that_is_done_twice() {
    let bench = Bench::new();
    let part = std::fs::read_to_string(example_folder().join("voom_worker.py")).unwrap();
    let line = "known = worker.answers.get(key)";
    assert!(part.contains(line));
    let part = part.replace(
        line,
        &format!("{line}\n            known = known and known[1] and known"),
    );
    std::fs::write(bench.path("voom_worker.py"), part).unwrap();

    let body = "time.sleep(0.5); return result(50)";

    assert_eq!(
        bench.broken_with(bench.0.path(), body).await,
        ["scorer::works_once_for_one_key"]
    );
}

/// Writes its process number and its variables to files, and then does not end.
#[cfg(unix)]
struct EndlessTool {
    bench: Bench,
    harness: Harness,
}

#[cfg(unix)]
impl EndlessTool {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let bench = Bench::new();
        let tool_path = bench.path("ffmpeg");
        let text = format!(
            "#!/bin/sh\ncd '{}'\n{} > variables\necho $$ > part\n{} part number\nexec {} 300\n",
            bench.0.path().display(),
            tool("env").display(),
            tool("mv").display(),
            tool("sleep").display()
        );
        std::fs::write(&tool_path, text).unwrap();
        std::fs::set_permissions(&tool_path, PermissionsExt::from_mode(0o755)).unwrap();
        let script = example_folder().join("ssim_scorer.py");
        let harness = Harness::new(tool("python3"))
            .args([OsString::from("-B"), script.into()])
            .clean_env()
            .env("VOOM_FFMPEG_BIN", tool_path.to_str().unwrap());
        Self { bench, harness }
    }

    fn request(&self) -> OperationRequest {
        let video = self.bench.path("old.mkv");
        let expected = json!({"size_bytes": 1, "content_hash": "blake3:0"});
        OperationRequest {
            operation: OperationKind::ScoreQuality,
            lease_id: LeaseId(1),
            payload: json!({
                "converted_path": video,
                "converted_expected": expected,
                "original_path": video,
                "original_expected": expected,
                "scorers": ["example.ssim"],
                "changes": PLAIN,
            }),
            heartbeat_deadline_ms: 60_000,
            progress_idle_deadline_ms: 60_000,
        }
    }

    async fn started(&self) -> String {
        let begin = Instant::now();
        loop {
            if let Ok(number) = std::fs::read_to_string(self.bench.path("number")) {
                return number.trim().to_owned();
            }
            assert!(begin.elapsed() < Duration::from_mins(1), "it did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[cfg(unix)]
async fn assert_ends(number: &str) {
    let begin = Instant::now();
    loop {
        let state = Command::new(tool("ps"))
            .args(["-o", "stat=", "-p", number])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
        if state.is_empty() || state.starts_with('Z') {
            return;
        }
        assert!(begin.elapsed() < Duration::from_mins(1), "it still runs");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn example_ends_its_tool_when_nobody_waits_for_the_answer() {
    let endless = EndlessTool::new();
    let launch = endless.harness.launch().await.unwrap();
    let client = HttpClient::new(launch.bound);
    let answer = client
        .dispatch(&launch.credentials, "endless", endless.request())
        .await
        .unwrap();
    let number = endless.started().await;

    drop(answer);

    assert_ends(&number).await;
    let variables = std::fs::read_to_string(endless.bench.path("variables")).unwrap();
    assert!(variables.contains("VOOM_WORKER_ID="), "{variables}");
    assert!(!variables.contains("VOOM_WORKER_SECRET"), "{variables}");
}

#[cfg(unix)]
#[tokio::test]
async fn example_ends_its_tool_when_stdin_closes() {
    let endless = EndlessTool::new();
    let launch = endless.harness.launch().await.unwrap();
    let client = HttpClient::new(launch.bound);
    let _answer = client
        .dispatch(&launch.credentials, "endless", endless.request())
        .await
        .unwrap();
    let number = endless.started().await;

    let status = launch.shutdown(Duration::from_secs(30)).await.unwrap();

    assert!(status.success());
    assert_ends(&number).await;
}

#[tokio::test]
async fn a_worker_without_scorers_fails() {
    let bench = Bench::new();
    let files = ScoredFiles {
        converted: bench.path("old.mkv"),
        original: bench.path("old.mkv"),
        changes: PLAIN,
    };

    let harness = Harness::new(env!("CARGO_BIN_EXE_echo-worker"));
    let report = run(&harness, &files, LONGEST_SILENCE)
        .await
        .expect("the worker starts");

    assert_eq!(report.checks.failed[0].0, "scorer::lists_scorers");
}
