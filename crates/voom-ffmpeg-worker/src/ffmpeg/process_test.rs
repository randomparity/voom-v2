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
        output_retrying_etxtbsy(&mut command)
            .await
            .unwrap()
            .status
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
