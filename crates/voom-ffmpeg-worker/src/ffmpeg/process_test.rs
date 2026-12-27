use tokio::process::Command;
use voom_worker_protocol::{ToolRunRecorder, ToolRunReport};

use super::*;

#[test]
fn text_file_busy_is_detected_for_etxtbsy_only() {
    // ETXTBSY (os error 26) is the transient exec race we retry: another
    // thread's fork briefly inherited a writable fd to a freshly written
    // executable. ENOENT and other errors are real failures we must not retry.
    assert!(is_text_file_busy(&std::io::Error::from_raw_os_error(26)));
    assert!(!is_text_file_busy(&std::io::Error::from_raw_os_error(2)));
    assert!(!is_text_file_busy(&std::io::Error::other(
        "not an os error"
    )));
}

#[tokio::test]
async fn media_spawn_stamps_actual_caller_identity() {
    let mut command = Command::new("sh");
    command.args(["-c", "test \"$VOOM_MEDIA_CALLER_PID\" = \"$PPID\""]);
    command.env("VOOM_MEDIA_CALLER_PID", "wrong inherited identity");
    assert!(
        spawn_retrying_etxtbsy(&mut command)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .success()
    );
}

fn failed_output(stderr: &str) -> std::process::Output {
    use std::os::unix::process::ExitStatusExt as _;
    std::process::Output {
        status: std::process::ExitStatus::from_raw(218 << 8),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

#[test]
fn command_error_drops_long_format_lists_and_keeps_the_cause() {
    let formats = "yuv420p yuv422p ".repeat(300);
    let message = command_error(
        MediaTool::Ffmpeg,
        &failed_output(&format!(
            "[graph] Impossible to convert between the formats supported by the filters\n\
         [graph]   src: cuda\n[graph]   dst: {formats}\n\
         [vf#0:0] Error reinitializing filters!\n"
        )),
    );

    assert!(message.len() < 700, "{} bytes: {message}", message.len());
    assert!(
        message.starts_with("status 218: [graph] Impossible to convert"),
        "{message}"
    );
    assert!(message.contains("src: cuda\n"), "{message}");
    assert!(message.contains("dst: yuv420p yuv422p"), "{message}");
    assert!(
        message.ends_with("Error reinitializing filters!\n"),
        "{message}"
    );
}

#[test]
fn command_error_keeps_an_error_written_after_carriage_return_progress() {
    let progress = "frame=  100 fps= 50 q=28.0 size=    1024KiB time=00:00:04.00\r".repeat(20);
    let message = command_error(
        MediaTool::Ffmpeg,
        &failed_output(&format!("{progress}No space left on device\n")),
    );

    assert!(
        message.ends_with("\rNo space left on device\n"),
        "{message}"
    );
}

#[test]
fn command_error_keeps_the_cause_after_a_long_path() {
    let path = "folder/".repeat(100);
    let message = command_error(
        MediaTool::Ffmpeg,
        &failed_output(&format!(
            "Error opening output {path}title.mkv: No such file or directory\n"
        )),
    );

    assert!(
        message.contains("Error opening output folder/"),
        "{message}"
    );
    assert!(
        message.ends_with("title.mkv: No such file or directory\n"),
        "{message}"
    );
}

#[test]
fn command_error_shortens_multibyte_lines_on_a_character_boundary() {
    let message = command_error(
        MediaTool::Ffmpeg,
        &failed_output(&format!("x{}", "é".repeat(1000))),
    );

    assert!(message.contains("[1602 bytes omitted]"), "{message}");
}

#[tokio::test]
async fn failed_and_timed_out_commands_are_recorded() {
    for (script, timeout, exit_code, failure, log) in [
        ("echo broken >&2; exit 3", 5_000, Some(3), None, "broken\n"),
        ("exec sleep 30", 50, None, Some("ffmpeg timed out"), ""),
    ] {
        let (recorder, mut reports) = ToolRunRecorder::channel();
        let mut config = FfmpegConfig::new(
            "ffmpeg".into(),
            "ffprobe".into(),
            "8.1".to_owned(),
            Duration::from_millis(timeout),
        );
        config.tool_runs = recorder;
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);

        let result = run_ffmpeg_command(&config, command, ToolRunPurpose::Encode).await;

        assert!(result.is_err(), "{script}");
        let (Some(ToolRunReport::Started(start)), Some(ToolRunReport::Ended(end))) =
            (reports.try_next(), reports.try_next())
        else {
            unreachable!("a run reports its start and its end: {script}")
        };
        assert_eq!(start.args, ["-c", script]);
        assert_eq!(start.tool_version.as_deref(), Some("8.1"));
        assert_eq!(
            (end.exit_code, end.failure.as_deref()),
            (exit_code, failure)
        );
        assert_eq!(end.log_tail, log);
    }
}

/// Runs the installed `FFmpeg` and calls it frozen after half a second.
async fn run_with_short_freeze(args: &[&str]) -> (Result<(), String>, Option<String>) {
    let (recorder, mut reports) = ToolRunRecorder::channel();
    let mut config = FfmpegConfig::new(
        "ffmpeg".into(),
        "ffprobe".into(),
        "8.1".to_owned(),
        Duration::from_mins(1),
    );
    config.tool_runs = recorder;
    config.frozen_after = Duration::from_millis(500);
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-v", "error"])
        .args(args)
        .args(["-f", "null", "-"])
        .kill_on_drop(true);
    let result = run_ffmpeg_command(&config, command, ToolRunPurpose::Encode).await;
    reports.try_next();
    let Some(ToolRunReport::Ended(end)) = reports.try_next() else {
        unreachable!("a run reports its end")
    };
    (
        result.map(|_| ()).map_err(|err| err.to_string()),
        end.failure,
    )
}

#[cfg(target_os = "linux")]
fn pipe_in(dir: &std::path::Path) -> std::path::PathBuf {
    let pipe = dir.join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    pipe
}

/// It needs hardly any processor time, but it moves data.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_copy_from_slow_storage_is_not_stopped() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let pipe = pipe_in(dir.path());
    let target = pipe.clone();
    let storage = std::thread::spawn(move || {
        let mut file = std::fs::File::create(target).unwrap();
        for _ in 0..30 {
            file.write_all(&[128; 5000])?;
            std::thread::sleep(Duration::from_millis(50));
        }
        std::io::Result::Ok(())
    });

    let source = pipe.to_str().unwrap();
    let (result, recorded) = run_with_short_freeze(&["-f", "u8", "-i", source, "-c", "copy"]).await;

    assert_eq!((result, recorded), (Ok(()), None));
    storage.join().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_frozen_ffmpeg_is_stopped_and_the_cause_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    // Nobody writes to this pipe, so FFmpeg waits for ever.
    let pipe = pipe_in(dir.path());

    let (result, recorded) =
        run_with_short_freeze(&["-f", "u8", "-i", pipe.to_str().unwrap()]).await;

    let cause = "ffmpeg froze: it did almost nothing for 0 minutes";
    assert!(result.unwrap_err().contains(cause));
    assert_eq!(recorded.as_deref(), Some(cause));
}

#[tokio::test]
async fn an_ffmpeg_that_works_longer_than_the_freeze_limit_is_not_stopped() {
    let started = std::time::Instant::now();
    let (result, recorded) = run_with_short_freeze(&[
        "-re",
        "-f",
        "lavfi",
        "-i",
        // Processor time counts in steps of 10 ms. At 300 frames per second there is one about every
        // 30 ms, at 30 only every 250 ms.
        "testsrc2=size=1920x1080:rate=300:duration=1.5",
    ])
    .await;

    assert_eq!((result, recorded), (Ok(()), None));
    assert!(started.elapsed() > Duration::from_secs(1));
}

#[tokio::test]
async fn one_opus_message_per_matroska_track_of_ffmpeg_8_0_is_no_error() {
    let first = "[opus @ 0x55ab262a2e80] Error parsing Opus packet header.";
    let second = "[opus @ 0x555c8757e080] Error parsing Opus packet header.";
    let other = "[matroska,webm @ 0x55ab26263000] Invalid track number 15878";
    let again = "    Last message repeated 1 times";
    let directory = tempfile::tempdir().unwrap();
    let config = |format: &str, codecs: &str, status: u8| {
        let ffprobe = directory.path().join("ffprobe");
        let script = format!(
            "#!/bin/sh\nprintf 'codec_name=%s\\n' {codecs}\necho format_name={format}\nexit {status}\n"
        );
        voom_test_support::executable::write_executable(&ffprobe, script).unwrap();
        FfmpegConfig::new(
            "ffmpeg".into(),
            ffprobe,
            "test".to_owned(),
            Duration::from_secs(10),
        )
    };
    let stock = Some("ffmpeg version 8.0.1-3ubuntu2 Copyright (c) 2000-2025");
    let film = Path::new("film.mkv");
    let two = [first, "", second].join("\n");

    let matroska = config("matroska,webm", "h264 opus aac opus", 0);
    for version in [
        stock,
        Some("ffmpeg version n8.0 Copyright (c) 2000-2025"),
        Some("ffprobe version 8.0.3"),
    ] {
        assert!(error_lines(&matroska, &two, version, film).await.is_empty());
        // The damaged packet can have another address than the end of the same track.
        let third = first.replace("e80", "f80");
        for damage in [other, again, first, &third] {
            let messages = [first, second, damage].join("\n");
            let errors = error_lines(&matroska, &messages, version, film).await;
            assert_eq!(errors, [damage]);
        }
    }
    for version in [
        None,
        Some("ffmpeg version 8.0.4"),
        Some("ffmpeg version 8.1"),
        Some("ffmpeg version 9.0.3"),
        Some("ffmpeg version 18.0"),
        Some("ffmpeg version N-118000-g8.0"),
    ] {
        let errors = error_lines(&matroska, &two, version, film).await;
        assert_eq!(errors, [first, second]);
    }
    for (format, codecs, status, errors) in [
        ("mpegts", "opus opus", 0, 2),
        ("matroska,webm", "h264 opus", 0, 1),
        ("matroska,webm", "opus opus", 1, 2),
    ] {
        let config = config(format, codecs, status);
        assert_eq!(error_lines(&config, &two, stock, film).await.len(), errors);
    }
}
