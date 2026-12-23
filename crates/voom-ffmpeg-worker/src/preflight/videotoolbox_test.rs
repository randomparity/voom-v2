#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use std::ffi::OsStr;

use super::super::process::FfmpegChild;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use super::super::process::resolve_binary;
use super::*;
use voom_worker_protocol::{VIDEOTOOLBOX_PREFLIGHT_BUDGET, VIDEOTOOLBOX_PREFLIGHT_MAX_STAGES};

#[test]
fn videotoolbox_stage_budget_matches_supervisor_deadline() {
    assert_eq!(VIDEOTOOLBOX_PREFLIGHT_MAX_STAGES, 29);
    assert_eq!(PROBE_TIMEOUT, Duration::from_secs(15));
    assert_eq!(VIDEOTOOLBOX_PREFLIGHT_BUDGET, Duration::from_secs(465));
}

#[test]
fn platform_identity_hash_is_normalized_and_errors_do_not_disclose_raw_uuid() {
    let raw_uuid = "e4ad1c3f-8b4a-4e4e-a9ad-9a0123456789";
    let ioreg = format!("\"IOPlatformUUID\" = \"{raw_uuid}\"");
    let normalized = parse_ioreg_platform_uuid(&ioreg).unwrap();
    let resource_id = platform_resource_id(&normalized).unwrap();

    assert_eq!(normalized, raw_uuid.to_ascii_uppercase());
    assert_eq!(resource_id.len(), 64);
    assert!(!resource_id.contains(raw_uuid));

    let malformed = "secret-platform-value";
    let error = parse_ioreg_platform_uuid(&format!("\"IOPlatformUUID\" = \"{malformed}\""))
        .unwrap_err()
        .to_string();
    assert!(!error.contains(malformed));
}

#[cfg(unix)]
#[test]
fn failed_identity_command_redacts_partial_platform_output() {
    let raw_uuid = "E4AD1C3F-8B4A-4E4E-A9AD-9A0123456789";
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("printf '\"IOPlatformUUID\" = \"{raw_uuid}\"'; exit 1"),
        ])
        .output();

    let error = redacted_command_text("ioreg platform identity", output)
        .unwrap_err()
        .to_string();

    assert!(error.contains("ioreg platform identity exited with status 1"));
    assert!(!error.contains(raw_uuid));
}

#[test]
fn capacity_progress_requires_a_positive_frame() {
    assert!(!progress_reports_frame("frame=0\nprogress=continue\n"));
    assert!(progress_reports_frame("frame=1\nprogress=continue\n"));
}

#[test]
fn videotoolbox_capacity_command_forbids_software_fallback() {
    let input = Path::new("input.mov");
    let command = videotoolbox_capacity_command(
        Path::new("ffmpeg"),
        CapacityInput::Hardware(input),
        "hevc_videotoolbox",
        "yuv420p10le",
        Path::new("progress.txt"),
    );
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    assert!(args.windows(2).any(|pair| pair == ["-allow_sw", "0"]));
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-hwaccel_output_format", "videotoolbox_vld"])
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-c:v", "hevc_videotoolbox"])
    );
    assert!(args.windows(2).any(|pair| pair == ["-profile:v", "main10"]));
}

#[test]
fn videotoolbox_decoder_smoke_commands_are_hardware_only() {
    for spec in VIDEOTOOLBOX_FIXTURE_SPECS {
        let fixture = VideoToolboxFixture {
            spec,
            path: PathBuf::from(format!("{}.mkv", spec.name)),
        };
        let args = videotoolbox_decoder_smoke_command(Path::new("ffmpeg"), &fixture)
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let profile = if spec.pixel_format == "yuv420p10le" {
            "main10"
        } else {
            "main"
        };

        assert_eq!(
            args,
            [
                "-hide_banner",
                "-nostdin",
                "-hwaccel",
                "videotoolbox",
                "-hwaccel_output_format",
                "videotoolbox_vld",
                "-i",
                &format!("{}.mkv", spec.name),
                "-frames:v",
                "1",
                "-an",
                "-c:v",
                "hevc_videotoolbox",
                "-allow_sw",
                "0",
                "-b:v",
                "4M",
                "-profile:v",
                profile,
                "-f",
                "null",
                "-",
            ],
            "decoder smoke command drifted for {}",
            spec.name
        );
    }
}

#[cfg(unix)]
#[test]
fn videotoolbox_capacity_runs_every_encoder_and_proven_decoder_group() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("capacity.log");
    let ffmpeg = capacity_ffmpeg_stub(temp.path(), &log);
    let probe_dir = ProbeDir::new("videotoolbox-capacity-test").unwrap();
    let fixtures = VIDEOTOOLBOX_FIXTURE_SPECS
        .into_iter()
        .map(|spec| VideoToolboxFixture {
            spec,
            path: temp.path().join(format!("{}.mkv", spec.name)),
        })
        .collect::<Vec<_>>();
    let decoders = all_videotoolbox_decoder_capabilities();

    prove_videotoolbox_capacity(
        &ffmpeg,
        &VideoToolboxPreflightConfig {
            resource_id: String::new(),
            max_sessions: 1,
        },
        &probe_dir,
        &fixtures,
        &decoders,
    )
    .unwrap();

    let lines = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_capacity_groups(&lines, temp.path());
}

#[cfg(unix)]
fn all_videotoolbox_decoder_capabilities() -> Vec<VideoToolboxDecodeCapability> {
    vec![
        VideoToolboxDecodeCapability {
            codec: "h264".to_owned(),
            pixel_formats: vec!["yuv420p".to_owned()],
        },
        VideoToolboxDecodeCapability {
            codec: "hevc".to_owned(),
            pixel_formats: vec!["yuv420p".to_owned(), "yuv420p10le".to_owned()],
        },
        VideoToolboxDecodeCapability {
            codec: "av1".to_owned(),
            pixel_formats: vec!["yuv420p".to_owned(), "yuv420p10le".to_owned()],
        },
    ]
}

#[cfg(unix)]
fn assert_capacity_groups(lines: &[String], fixture_dir: &Path) {
    let expected = [
        (
            "testsrc2=size=256x256:rate=30",
            "h264_videotoolbox",
            "high",
            false,
        ),
        (
            "testsrc2=size=256x256:rate=30",
            "hevc_videotoolbox",
            "main",
            false,
        ),
        (
            "testsrc2=size=256x256:rate=30",
            "hevc_videotoolbox",
            "main10",
            false,
        ),
        ("h264-8.mkv", "h264_videotoolbox", "high", true),
        ("hevc-8.mkv", "hevc_videotoolbox", "main", true),
        ("hevc-10.mkv", "hevc_videotoolbox", "main10", true),
        ("av1-8.mkv", "hevc_videotoolbox", "main", true),
        ("av1-10.mkv", "hevc_videotoolbox", "main10", true),
    ];
    assert_eq!(lines.len(), expected.len(), "capacity groups: {lines:#?}");
    for (line, (input, encoder, profile, hardware)) in lines.iter().zip(expected) {
        let input = if hardware {
            fixture_dir.join(input).display().to_string()
        } else {
            input.to_owned()
        };
        assert!(line.contains(&input), "missing input `{input}` in `{line}`");
        assert!(line.contains(&format!("-c:v {encoder}")), "{line}");
        assert!(line.contains(&format!("-profile:v {profile}")), "{line}");
        assert!(
            line.contains("-allow_sw 0"),
            "software fallback allowed: {line}"
        );
        assert_eq!(line.contains("-hwaccel videotoolbox"), hardware, "{line}");
        assert_eq!(
            line.contains("-hwaccel_output_format videotoolbox_vld"),
            hardware,
            "{line}"
        );
    }
}

#[cfg(unix)]
fn capacity_ffmpeg_stub(dir: &Path, log: &Path) -> PathBuf {
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n\
         previous=''\n\
         for argument in \"$@\"; do\n\
           if test \"$previous\" = '-progress'; then\n\
             printf 'frame=1\\nprogress=continue\\n' > \"$argument\"\n\
           fi\n\
           previous=\"$argument\"\n\
         done\n\
         sleep 1\n",
        log = log.display(),
    );
    let path = dir.join("ffmpeg");
    voom_test_support::executable::write_executable(&path, body).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn capacity_failure_reaps_remaining_processes() {
    // `exec` so the reaped pid is `sleep` itself: dash forks a non-exec'd
    // command, and killing only the shell would orphan a 60s grandchild.
    let sleeper =
        FfmpegChild::spawn(Command::new("/bin/sh").args(["-c", "exec sleep 60"])).unwrap();
    let sleeper_pid = sleeper.id();
    let failing = FfmpegChild::spawn(Command::new("/bin/sh").args(["-c", "exit 2"])).unwrap();
    let mut children = vec![sleeper, failing];

    let result = wait_videotoolbox_capacity_children(
        "test",
        &mut children,
        std::time::Instant::now() + Duration::from_secs(2),
    );

    assert!(result.is_err());
    assert!(children.is_empty());
    let status = Command::new("/bin/kill")
        .args(["-0", &sleeper_pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
}

/// The probe's own read of the progress FIFO is the synchronization point: the
/// session is alive when the read starts and has exited before it returns a frame.
#[cfg(unix)]
#[test]
fn session_that_exits_while_its_progress_is_read_does_not_prove_overlap() {
    let temp = tempfile::tempdir().unwrap();
    let progress = temp.path().join("session.progress");
    let made = Command::new("mkfifo").arg(&progress).status().unwrap();
    assert!(made.success());
    let session =
        FfmpegChild::spawn(Command::new("/bin/sh").args(["-c", "exec sleep 60"])).unwrap();
    let pid = session.id().to_string();
    let writer_path = progress.clone();
    let writer = thread::spawn(move || {
        // Opening for write blocks until the probe opens the FIFO to read it.
        let mut fifo = std::fs::OpenOptions::new()
            .write(true)
            .open(writer_path)
            .unwrap();
        let killed = Command::new("/bin/kill")
            .args(["-KILL", &pid])
            .status()
            .unwrap();
        assert!(killed.success());
        wait_until_zombie(&pid);
        std::io::Write::write_all(&mut fifo, b"frame=1\nprogress=continue\n").unwrap();
    });
    let mut children = vec![session];

    let result = require_overlapping_first_frames(
        "test",
        &mut children,
        &[progress],
        std::time::Instant::now() + PROBE_TIMEOUT,
    );

    let error = result.unwrap_err().to_string();
    assert!(error.contains("before overlap proof"), "{error}");
    assert!(children.is_empty());
    writer.join().unwrap();
}

/// A zombie has exited but is not reaped, so the probe's next `try_wait` sees it.
#[cfg(unix)]
fn wait_until_zombie(pid: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if state.starts_with('Z') {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "session {pid} did not exit; process state `{state}`"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires the host FFmpeg VideoToolbox stack"]
fn real_videotoolbox_preflight_proves_host_pipelines() {
    let ffmpeg = resolve_binary(OsStr::new("ffmpeg"));
    let ffprobe = resolve_binary(OsStr::new("ffprobe"));
    let ioreg = command_text(
        "ioreg platform identity",
        command_output(Command::new("/usr/sbin/ioreg").args([
            "-rd1",
            "-c",
            "IOPlatformExpertDevice",
        ])),
    )
    .unwrap();
    let resource_id = platform_resource_id(&parse_ioreg_platform_uuid(&ioreg).unwrap()).unwrap();

    let report = preflight_with_videotoolbox(
        &ffmpeg,
        &ffprobe,
        &VideoToolboxPreflightConfig {
            resource_id,
            max_sessions: 1,
        },
    )
    .unwrap();

    let report = report.videotoolbox.unwrap();
    assert_eq!(report.encoders.len(), 2);
    assert!(!report.decoders.is_empty());
}
