use super::*;

fn started(report: Option<ToolRunReport>) -> ToolRunStart {
    let Some(ToolRunReport::Started(start)) = report else {
        unreachable!("expected a start report, got {report:?}")
    };
    start
}

fn ended(report: Option<ToolRunReport>) -> ToolRunEnd {
    let Some(ToolRunReport::Ended(end)) = report else {
        unreachable!("expected an end report, got {report:?}")
    };
    end
}

fn sh(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script]);
    command
}

#[test]
fn an_exit_text_names_the_tool_and_the_signal_that_ended_it() {
    for (script, expected) in [
        ("exit 3", "status 3"),
        ("kill -KILL $$", "mkvmerge was ended by signal 9"),
    ] {
        let status = sh(script).status().unwrap();
        assert_eq!(MediaTool::Mkvmerge.exit_text(status), expected);
    }
}

#[test]
fn a_run_reports_the_command_first_and_then_its_result() {
    let (recorder, mut reports) = ToolRunRecorder::channel();
    let mut command = sh("echo oops >&2; exit 3");
    command
        .env("CUDA_VISIBLE_DEVICES", "GPU-1")
        .env("VOOM_WORKER_SECRET", "hidden");
    let run = recorder
        .start(
            &command,
            ToolRunPurpose::Encode,
            MediaTool::Ffmpeg,
            Some("8.1"),
        )
        .unwrap();
    let report = reports.try_next();
    assert!(!serde_json::to_string(&report).unwrap().contains("hidden"));
    let start = started(report);
    assert_eq!(start.program, "/bin/sh");
    assert_eq!(start.args, ["-c", "echo oops >&2; exit 3"]);
    assert_eq!(start.cuda_visible_devices.as_deref(), Some("GPU-1"));
    assert_eq!(start.tool_version.as_deref(), Some("8.1"));

    run.output(&command.output());
    let end = ended(reports.try_next());
    assert_eq!(end.run_id, start.run_id);
    assert_eq!(
        (end.exit_code, end.signal, end.failure),
        (Some(3), None, None)
    );
    assert_eq!(end.log_tail, "oops\n");
    assert_eq!(reports.try_next(), None);
}

#[cfg(unix)]
#[test]
fn a_killed_tool_reports_its_signal() {
    let (recorder, mut reports) = ToolRunRecorder::channel();
    let mut command = sh("kill -9 $$");
    let run = recorder
        .start(&command, ToolRunPurpose::Remux, MediaTool::Mkvmerge, None)
        .unwrap();
    run.output(&command.output());
    started(reports.try_next());
    let end = ended(reports.try_next());
    assert_eq!((end.exit_code, end.signal), (None, Some(9)));
}

#[test]
fn an_abandoned_run_is_reported_as_stopped() {
    let (recorder, mut reports) = ToolRunRecorder::channel();
    let run = recorder
        .start(&sh("true"), ToolRunPurpose::Probe, MediaTool::Ffprobe, None)
        .unwrap();
    drop(run);
    started(reports.try_next());
    let end = ended(reports.try_next());
    assert_eq!(end.exit_code, None);
    assert_eq!(end.failure.as_deref(), Some("the worker stopped the tool"));
}

#[test]
fn a_command_too_long_to_record_is_refused() {
    let (recorder, mut reports) = ToolRunRecorder::channel();
    let error = recorder
        .start(
            &sh(&"x".repeat(MAX_FRAME_BYTES)),
            ToolRunPurpose::Encode,
            MediaTool::Ffmpeg,
            None,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(reports.try_next(), None);
}

#[test]
fn the_longest_reports_fit_one_frame() {
    let report = ToolRunReport::Ended(ToolRunEnd {
        run_id: "a".repeat(32),
        duration_ms: u64::MAX,
        exit_code: Some(-1),
        signal: Some(9),
        failure: Some(log_tail(&[1; 10_000])),
        log_tail: log_tail(&[1; 10_000]),
    });
    let frame = ProgressFrame::ToolRun {
        lease_id: voom_core::LeaseId(u64::MAX),
        seq: u64::MAX,
        emitted_at: OffsetDateTime::now_utc(),
        report,
    };
    let encoded = serde_json::to_vec(&frame).unwrap();
    assert!(encoded.len() < MAX_FRAME_BYTES, "{}", encoded.len());
}

#[test]
fn a_log_keeps_its_end_within_the_limit() {
    let mut log = vec![b'a'; 9_000];
    log.extend_from_slice("é end".as_bytes());
    let tail = log_tail(&log);
    assert_eq!(tail.len(), MAX_TOOL_RUN_LOG_BYTES);
    assert!(tail.ends_with("é end"));
    assert!(log_tail(&[0xff; 9_000]).len() <= MAX_TOOL_RUN_LOG_BYTES);
}

#[test]
fn a_startup_line_is_told_apart_from_the_ready_line() {
    let (recorder, mut reports) = ToolRunRecorder::channel();
    drop(
        recorder
            .start(
                &sh("true"),
                ToolRunPurpose::StartupCheck,
                MediaTool::Ffmpeg,
                None,
            )
            .unwrap(),
    );
    let report = reports.try_next().unwrap();
    let line = format!(
        "{STARTUP_REPORT_PREFIX}{}\n",
        serde_json::to_string(&report).unwrap()
    );
    assert_eq!(parse_startup_report(&line).unwrap(), Some(report));
    assert_eq!(
        parse_startup_report("BOUND addr=127.0.0.1:1").unwrap(),
        None
    );
    assert!(parse_startup_report("TOOL_RUN {").is_err());
}

#[test]
fn a_repeated_run_is_reported_only_when_it_does_not_succeed() {
    let (recorder, mut reports) = ToolRunRecorder::channel();
    let recorder = recorder.only_failures();
    let start = |script| {
        let mut command = sh(script);
        let run = recorder
            .start(&command, ToolRunPurpose::Sample, MediaTool::Ffmpeg, None)
            .unwrap();
        (run, command.output())
    };
    let (run, output) = start("exit 0");
    run.output(&output);
    assert_eq!(reports.try_next(), None);

    let (run, output) = start("exit 1");
    run.output(&output);
    let begun = started(reports.try_next());
    let end = ended(reports.try_next());
    assert_eq!((end.run_id, end.exit_code), (begun.run_id, Some(1)));

    let (run, _) = start("exit 0");
    drop(run);
    started(reports.try_next());
    assert!(ended(reports.try_next()).failure.is_some());
}
