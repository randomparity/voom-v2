#![expect(
    clippy::expect_used,
    reason = "unit tests use expect for direct thread and process assertions"
)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use voom_core::{ErrorCode, FailureClass};

use super::*;

#[tokio::test]
async fn ffprobe_removed_after_config_maps_to_external_system_unavailable() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let media_path = dir.path().join("clip.bin");
    let write_result = std::fs::write(&media_path, b"not media");
    assert!(write_result.is_ok());
    let fake_ffprobe = write_fake_ffprobe(dir.path(), "exit 0\n");
    let Some(config) = configured_ffprobe(&fake_ffprobe) else {
        return;
    };
    assert!(std::fs::remove_file(fake_ffprobe).is_ok());

    let result = run_ffprobe_json(&media_path, &config).await;

    assert!(matches!(
        result.as_ref().map_err(FfprobeError::failure_class),
        Err(FailureClass::ExternalSystemUnavailable)
    ));
    assert!(matches!(
        result.as_ref().map_err(FfprobeError::error_code),
        Err(ErrorCode::ExternalSystemUnavailable)
    ));
}

#[tokio::test]
async fn helper_process_invalid_json_maps_to_malformed_worker_result() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let fake_ffprobe = write_fake_ffprobe(dir.path(), "printf 'not-json\\n'\nexit 0\n");
    let media_path = dir.path().join("clip.bin");
    let write_result = std::fs::write(&media_path, b"not media");
    assert!(write_result.is_ok());
    let Some(config) = configured_ffprobe(&fake_ffprobe) else {
        return;
    };

    let result = run_ffprobe_json(&media_path, &config).await;

    assert!(matches!(
        result.as_ref().map_err(FfprobeError::failure_class),
        Err(FailureClass::MalformedWorkerResult)
    ));
    assert!(matches!(
        result.as_ref().map_err(FfprobeError::error_code),
        Err(ErrorCode::MalformedWorkerResult)
    ));
}

#[tokio::test]
async fn ffprobe_config_captures_provider_version_from_helper() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let fake_ffprobe = write_fake_ffprobe(
        dir.path(),
        "printf '{\"format\":{\"format_name\":\"mov,mp4\"},\"streams\":[]}\\n'\n",
    );

    let Some(config) = configured_ffprobe(&fake_ffprobe) else {
        return;
    };

    assert_eq!(config.provider_version(), "test-helper");
}

#[test]
fn ffprobe_config_rejects_missing_dependency() {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };

    let result = FfprobeConfig::from_env_pairs([(
        FFPROBE_BIN_ENV,
        dir.path().join("missing-ffprobe").as_os_str(),
    )]);

    assert!(result.is_err());
    let Err(error) = result else {
        return;
    };
    assert_eq!(config_error_kind(&error), ConfigErrorKind::Io);
    let FfprobeConfigError::Io {
        binary: _,
        operation,
        source: _,
    } = error
    else {
        return;
    };
    assert_eq!(operation, "start version check");
}

#[test]
fn ffprobe_config_timeout_kills_and_reaps_version_child() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let pid_file = dir.path().join("ffprobe.pid");
    let fake_ffprobe = write_executable(
        dir.path(),
        &format!(
            "#!/bin/sh\n\
             if [ \"${{1:-}}\" = '-version' ]; then \
             printf '%s' $$ > '{}'; exec sleep 60; fi\n\
             exit 1\n",
            pid_file.display()
        ),
    );
    let short_timeout = Duration::from_secs(2);
    let (pid, result) = std::thread::scope(|scope| {
        let probe = scope.spawn(|| {
            FfprobeConfig::from_bin_with_version_timeout(
                fake_ffprobe.into_os_string(),
                short_timeout,
            )
        });
        let pid = wait_for_pid_file(&pid_file, Duration::from_secs(5));
        let result = probe.join().expect("version probe thread should not panic");
        (pid, result)
    });

    let error = result.expect_err("hung version probe should time out");
    assert!(error.to_string().contains("version check exceeded"));
    assert_eq!(config_error_kind(&error), ConfigErrorKind::Timeout);
    let FfprobeConfigError::Timeout { binary: _, timeout } = error else {
        return;
    };
    assert_eq!(timeout, short_timeout);
    assert_process_exited(pid.trim());
}

#[test]
fn version_timeout_cleanup_try_reaps_after_termination_failure() {
    let mut try_reaped = false;
    let binary = Path::new("ffprobe-test");

    let result = try_reap_version_child_after_termination_failure(
        binary,
        io::Error::other("termination failed"),
        || {
            try_reaped = true;
            Ok(None)
        },
    );

    assert!(
        try_reaped,
        "non-blocking reap must be attempted after termination fails"
    );
    assert!(result.is_err());
    let Err(error) = result else {
        return;
    };
    assert_eq!(config_error_kind(&error), ConfigErrorKind::Io);
    let FfprobeConfigError::Io {
        binary: actual_binary,
        operation,
        source,
    } = error
    else {
        return;
    };
    assert_eq!(actual_binary, binary);
    assert_eq!(operation, "terminate timed-out version check");
    assert_eq!(source.to_string(), "termination failed");
}

#[test]
fn version_timeout_cleanup_maps_try_reap_failure() {
    let binary = Path::new("ffprobe-test");

    let result = try_reap_version_child_after_termination_failure(
        binary,
        io::Error::other("termination failed"),
        || Err(io::Error::other("try reap failed")),
    );

    assert!(result.is_err());
    let Err(error) = result else {
        return;
    };
    assert_eq!(config_error_kind(&error), ConfigErrorKind::Io);
    let FfprobeConfigError::Io {
        binary: actual_binary,
        operation,
        source,
    } = error
    else {
        return;
    };
    assert_eq!(actual_binary, binary);
    assert_eq!(operation, "reap timed-out version check");
    assert_eq!(source.to_string(), "try reap failed");
}

#[test]
fn ffprobe_config_rejects_nonzero_version_probe() {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let fake_ffprobe = write_executable(
        dir.path(),
        "#!/bin/sh\necho 'dependency unavailable' 1>&2\nexit 42\n",
    );

    let result = FfprobeConfig::from_env_pairs([(FFPROBE_BIN_ENV, fake_ffprobe.as_os_str())]);

    assert!(result.is_err());
    let Err(error) = result else {
        return;
    };
    assert_eq!(config_error_kind(&error), ConfigErrorKind::Exit);
    let FfprobeConfigError::Exit {
        binary: _,
        status,
        stderr,
    } = error
    else {
        return;
    };
    assert_eq!(status.code(), Some(42));
    assert_eq!(stderr, "dependency unavailable");
}

#[test]
fn ffprobe_config_rejects_malformed_version_output() {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let fake_ffprobe = write_executable(
        dir.path(),
        "#!/bin/sh\nprintf 'unexpected version output\\n'\nexit 0\n",
    );

    let result = FfprobeConfig::from_env_pairs([(FFPROBE_BIN_ENV, fake_ffprobe.as_os_str())]);

    assert!(result.is_err());
    let Err(error) = result else {
        return;
    };
    assert_eq!(config_error_kind(&error), ConfigErrorKind::MalformedVersion);
    let FfprobeConfigError::MalformedVersion { binary: _, output } = error else {
        return;
    };
    assert_eq!(output, "unexpected version output\n");
}

#[test]
fn malformed_media_stderr_matches_structural_faults_only() {
    assert!(is_malformed_media_stderr(
        "clip.mkv: Invalid data found when processing input"
    ));
    assert!(is_malformed_media_stderr("moov atom not found"));
    assert!(is_malformed_media_stderr("Error opening input file"));
    // Transient / build-dependent diagnostics must NOT be treated as permanent.
    assert!(!is_malformed_media_stderr("clip.mkv: End of file"));
    assert!(!is_malformed_media_stderr("partial file"));
    assert!(!is_malformed_media_stderr("Unknown format"));
    assert!(!is_malformed_media_stderr(
        "Could not find codec parameters"
    ));
    assert!(!is_malformed_media_stderr(""));
}

#[tokio::test]
async fn nonzero_exit_with_malformed_signature_maps_to_malformed_media() {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let media_path = dir.path().join("clip.mkv");
    assert!(std::fs::write(&media_path, b"garbage").is_ok());
    // A real-shaped ffprobe failure: non-zero exit, structural-fault stderr.
    let ffprobe = write_fake_ffprobe(
        dir.path(),
        "echo 'clip.mkv: Invalid data found when processing input' 1>&2\nexit 1\n",
    );
    let Some(config) = configured_ffprobe(&ffprobe) else {
        return;
    };

    let result = run_ffprobe_json(&media_path, &config).await;

    assert!(
        matches!(
            result.as_ref().map_err(FfprobeError::failure_class),
            Err(FailureClass::MalformedMedia)
        ),
        "expected MalformedMedia, got {result:?}"
    );
    assert!(matches!(
        result.as_ref().map_err(FfprobeError::error_code),
        Err(ErrorCode::MalformedMedia)
    ));
}

#[tokio::test]
async fn nonzero_exit_without_signature_stays_external_system_unavailable() {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let media_path = dir.path().join("clip.mkv");
    assert!(std::fs::write(&media_path, b"garbage").is_ok());
    // A transient-looking failure (no structural-fault signature) stays retriable.
    let ffprobe = write_fake_ffprobe(dir.path(), "echo 'clip.mkv: End of file' 1>&2\nexit 1\n");
    let Some(config) = configured_ffprobe(&ffprobe) else {
        return;
    };

    let result = run_ffprobe_json(&media_path, &config).await;

    assert!(
        matches!(
            result.as_ref().map_err(FfprobeError::failure_class),
            Err(FailureClass::ExternalSystemUnavailable)
        ),
        "expected ExternalSystemUnavailable, got {result:?}"
    );
}

fn write_fake_ffprobe(dir: &Path, body: &str) -> PathBuf {
    let script = format!(
        "#!/bin/sh\n\
         if [ \"${{1:-}}\" = '-version' ]; then printf 'ffprobe version test-helper Copyright\\n'; exit 0; fi\n\
         {body}"
    );
    write_executable(dir, &script)
}

fn configured_ffprobe(path: &Path) -> Option<FfprobeConfig> {
    let result = FfprobeConfig::from_env_pairs([(FFPROBE_BIN_ENV, path.as_os_str())]);
    assert!(result.is_ok());
    result.ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigErrorKind {
    Profile,
    Io,
    Timeout,
    Exit,
    MalformedVersion,
}

const fn config_error_kind(error: &FfprobeConfigError) -> ConfigErrorKind {
    match error {
        FfprobeConfigError::Profile(_) => ConfigErrorKind::Profile,
        FfprobeConfigError::Io {
            binary: _,
            operation: _,
            source: _,
        } => ConfigErrorKind::Io,
        FfprobeConfigError::Timeout {
            binary: _,
            timeout: _,
        } => ConfigErrorKind::Timeout,
        FfprobeConfigError::Exit {
            binary: _,
            status: _,
            stderr: _,
        } => ConfigErrorKind::Exit,
        FfprobeConfigError::MalformedVersion {
            binary: _,
            output: _,
        } => ConfigErrorKind::MalformedVersion,
    }
}

fn write_executable(dir: &Path, script: &str) -> PathBuf {
    let path = dir.join("ffprobe");
    let write_result = voom_test_support::executable::write_executable(&path, script);
    assert!(write_result.is_ok(), "{write_result:?}");
    path
}

fn wait_for_pid_file(path: &Path, timeout: Duration) -> String {
    let started = Instant::now();
    loop {
        if let Ok(pid) = std::fs::read_to_string(path) {
            return pid;
        }
        assert!(
            started.elapsed() < timeout,
            "ffprobe helper did not create PID file {}",
            path.display()
        );
        std::thread::yield_now();
    }
}

fn assert_process_exited(pid: &str) {
    let status = std::process::Command::new("kill")
        .arg("-0")
        .arg(pid)
        .stderr(Stdio::null())
        .status()
        .expect("process existence check should launch");
    assert!(!status.success(), "child process {pid} still exists");
}

#[tokio::test]
async fn probe_spawn_seams_stamp_actual_caller_identity() {
    let mut asynchronous = Command::new("sh");
    asynchronous.args(["-c", "test \"$VOOM_MEDIA_CALLER_PID\" = \"$PPID\""]);
    asynchronous.env("VOOM_MEDIA_CALLER_PID", "wrong inherited identity");
    assert!(
        command_output(&mut asynchronous)
            .await
            .expect("caller identity probe must run")
            .status
            .success()
    );
    let mut synchronous = std::process::Command::new("sh");
    synchronous.args(["-c", "test \"$VOOM_MEDIA_CALLER_PID\" = \"$PPID\""]);
    synchronous.env("VOOM_MEDIA_CALLER_PID", "wrong inherited identity");
    assert!(
        spawn_with_retry(&mut synchronous)
            .expect("caller identity probe must run")
            .wait()
            .expect("caller identity probe must run")
            .success()
    );
}

#[tokio::test]
async fn option_like_probe_path_is_rejected_before_spawn() {
    let dir = tempfile::tempdir().expect("temp directory");
    let config = FfprobeConfig {
        ffprobe_bin: dir.path().join("missing-ffprobe").into_os_string(),
        provider_version: "test".to_owned(),
        probe_timeout: FFPROBE_TIMEOUT,
        tool_runs: ToolRunRecorder::default(),
    };
    for path in ["-clip.mkv", "-"] {
        let err = run_ffprobe_json(Path::new(path), &config)
            .await
            .expect_err("option-like path must be rejected without spawning the missing binary");
        assert_eq!(err.failure_class(), FailureClass::WorkerConfigInvalid);
        assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
        assert_eq!(err.payload()["stage"], "input_path");
    }
}

#[tokio::test]
async fn non_option_like_probe_paths_reach_the_spawn_boundary() {
    let dir = tempfile::tempdir().expect("temp directory");
    let config = FfprobeConfig {
        ffprobe_bin: dir.path().join("missing-ffprobe").into_os_string(),
        provider_version: "test".to_owned(),
        probe_timeout: FFPROBE_TIMEOUT,
        tool_runs: ToolRunRecorder::default(),
    };
    for path in ["clip.mkv", "./-clip.mkv", "/media/-clip.mkv"] {
        let err = run_ffprobe_json(Path::new(path), &config)
            .await
            .expect_err("ordinary paths must reach the missing binary");
        assert_eq!(err.error_code(), ErrorCode::ExternalSystemUnavailable);
        assert_eq!(err.payload()["stage"], "spawn");
    }
}

#[test]
fn invalid_profile_after_binary_is_rejected_before_dependency_execution() {
    for value in ["", "Container", "guess"] {
        let error = FfprobeConfig::from_env_pairs([
            (FFPROBE_BIN_ENV, OsStr::new("/missing-ffprobe")),
            ("VOOM_FFPROBE_PROFILE", OsStr::new(value)),
        ])
        .expect_err("an invalid selector must precede any spawn attempt");
        assert!(
            error.to_string().contains("VOOM_FFPROBE_PROFILE"),
            "{error}"
        );
    }
}

#[test]
fn verbose_version_failure_is_drained_before_classification() {
    let temp = tempfile::tempdir().expect("temporary helper directory");
    let binary = write_executable(
        temp.path(),
        "#!/bin/sh\nawk 'BEGIN {for (i=0;i<32768;i++) print \"engine diagnostic padding\"}' >&2\nprintf 'specific engine failure' >&2\nexit 125\n",
    );
    let error = FfprobeConfig::from_bin_with_version_timeout(
        binary.into_os_string(),
        Duration::from_secs(1),
    )
    .expect_err("verbose engine failure must remain an exit error");
    assert!(
        matches!(&error, FfprobeConfigError::Exit { stderr, .. } if stderr.contains("specific engine failure") && stderr.contains("[truncated]") && stderr.len() < 4200),
        "expected an exit diagnostic instead of a false timeout: {error}"
    );
}

#[test]
fn version_prefix_truncation_preserves_only_complete_tokens() {
    let temp = tempfile::tempdir().expect("temporary version fixture");
    for (version, valid) in [
        ("7.1 Copyright ", true),
        ("7.1\n", true),
        (&"x".repeat(5000), false),
    ] {
        let script = format!(
            "#!/bin/sh\nprintf 'ffprobe version {version}'\nawk 'BEGIN {{for(i=0;i<5000;i++) printf \"x\"}}'\n"
        );
        let binary = write_executable(temp.path(), &script);
        let result = FfprobeConfig::from_bin_with_version_timeout(
            binary.into_os_string(),
            Duration::from_secs(1),
        );
        if valid {
            assert_eq!(
                result
                    .expect("complete token survives banner truncation")
                    .provider_version(),
                "7.1"
            );
        } else {
            assert!(matches!(
                result,
                Err(FfprobeConfigError::MalformedVersion { .. })
            ));
        }
    }
}

#[test]
fn version_output_retention_is_bounded_while_draining() {
    let input = vec![b'x'; 100_000];
    let receiver = drain_version_pipe(Some(std::io::Cursor::new(input)), true);
    let retained = receiver
        .recv()
        .expect("drain result")
        .expect("drain output");
    assert!(
        retained.bytes.len() <= 4096,
        "draining must not retain the entire diagnostic stream"
    );
}

#[test]
fn successful_version_exit_still_waits_for_eof_under_its_deadline() {
    let temp = tempfile::tempdir().expect("temporary version fixture");
    let binary = write_executable(
        temp.path(),
        "#!/bin/sh\nprintf 'ffprobe version helper\\n'\nsleep 1 >&2 &\nexit 0\n",
    );
    let started = std::time::Instant::now();
    let result = FfprobeConfig::from_bin_with_version_timeout(
        binary.into_os_string(),
        Duration::from_millis(50),
    );
    assert!(matches!(result, Err(FfprobeConfigError::Timeout { .. })));
    assert!(started.elapsed() < Duration::from_millis(800));
}

#[test]
fn ffprobe_configuration_keeps_each_instances_selected_probe_budget() {
    let temp = tempfile::tempdir().expect("temporary profile fixtures");
    let binary = write_fake_ffprobe(temp.path(), "printf '{}\\n'\n");
    for (profile, seconds) in [("native", 30), ("container", 90)] {
        let config = FfprobeConfig::from_env_pairs([
            (FFPROBE_BIN_ENV, binary.as_os_str()),
            (FFPROBE_PROFILE_ENV, OsStr::new(profile)),
        ])
        .expect("valid independently selected profile");
        assert_eq!(config.probe_timeout, Duration::from_secs(seconds));
    }
}

#[cfg(unix)]
#[test]
fn non_unicode_ffprobe_profile_is_rejected_before_dependency_execution() {
    use std::os::unix::ffi::OsStrExt;
    let error = FfprobeConfig::from_env_pairs([
        (FFPROBE_BIN_ENV, OsStr::new("/missing-ffprobe")),
        (FFPROBE_PROFILE_ENV, OsStr::from_bytes(&[0xff])),
    ])
    .expect_err("non-Unicode selectors cannot silently become native");
    assert!(matches!(
        error,
        FfprobeConfigError::Profile(WorkerStartupError::InvalidUnicodeEnv { .. })
    ));
}

#[test]
fn container_version_probe_outlasts_the_native_version_deadline() {
    // Timing is the contract here: the container version command must survive beyond
    // the native four-second deadline, while the native instance still fails promptly.
    let temp = tempfile::tempdir().expect("temporary slow version helper");
    let binary = write_executable(
        temp.path(),
        "#!/bin/sh\n/bin/sleep 5\nprintf 'ffprobe version slow-helper\\n'\n",
    );
    std::thread::scope(|scope| {
        let native = scope.spawn(|| {
            FfprobeConfig::from_env_pairs([
                (FFPROBE_BIN_ENV, binary.as_os_str()),
                (FFPROBE_PROFILE_ENV, OsStr::new("native")),
            ])
        });
        let container = FfprobeConfig::from_env_pairs([
            (FFPROBE_BIN_ENV, binary.as_os_str()),
            (FFPROBE_PROFILE_ENV, OsStr::new("container")),
        ])
        .expect("the configured container version probe must get its selected bound");
        assert_eq!(container.provider_version(), "slow-helper");
        assert!(matches!(
            native.join().expect("native probe thread"),
            Err(FfprobeConfigError::Timeout { .. })
        ));
    });
}
