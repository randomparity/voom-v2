use std::path::{Path, PathBuf};

use super::process::command_output;
use super::*;

#[test]
fn preflight_rejects_missing_ffmpeg() {
    let temp = tempfile::tempdir().unwrap();
    let ffprobe = stub_bin(
        temp.path(),
        "ffprobe",
        "#!/bin/sh\necho 'ffprobe version 7.0'\n",
    );

    assert!(preflight_with_paths(&temp.path().join("missing-ffmpeg"), &ffprobe).is_err());
}

#[test]
fn process_env_parsing_reports_nvidia_before_other_backend_errors() {
    let output = run_process_env_probe(&[
        (NVIDIA_DEVICE_ENV, "0"),
        (VAAPI_DEVICE_ENV, "invalid"),
        (VIDEOTOOLBOX_RESOURCE_ID_ENV, "invalid"),
    ]);

    assert!(
        output.contains("NVIDIA device must be a full GPU- UUID"),
        "NVIDIA parsing must retain precedence over later backend errors: {output}"
    );
}

#[test]
fn process_env_parsing_rejects_multiple_valid_backend_configs() {
    let output = run_process_env_probe(&[
        (
            NVIDIA_DEVICE_ENV,
            "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        ),
        (VAAPI_DEVICE_ENV, "0000:f4:00.0"),
        (
            VIDEOTOOLBOX_RESOURCE_ID_ENV,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
    ]);

    assert!(
        output.contains("NVIDIA, VAAPI, and VideoToolbox configurations are mutually exclusive"),
        "the coordinator must reject rather than choose among configured backends: {output}"
    );
}

fn run_process_env_probe(environment: &[(&str, &str)]) -> String {
    let temp = tempfile::tempdir().unwrap();
    let result_path = temp.path().join("result.txt");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .arg("--exact")
        .arg("preflight::tests::process_env_probe_child")
        .arg("--nocapture")
        .env("VOOM_PREFLIGHT_ENV_PROBE", "1")
        .env("VOOM_PREFLIGHT_ENV_PROBE_OUTPUT", &result_path)
        .env(FFMPEG_PROFILE_ENV, "native")
        .env(FFPROBE_PROFILE_ENV, "native")
        .env_remove(NVIDIA_DEVICE_ENV)
        .env_remove(NVIDIA_MAX_SESSIONS_ENV)
        .env_remove(VAAPI_DEVICE_ENV)
        .env_remove(VAAPI_MAX_SESSIONS_ENV)
        .env_remove(VIDEOTOOLBOX_RESOURCE_ID_ENV)
        .env_remove(VIDEOTOOLBOX_MAX_SESSIONS_ENV);
    for (name, value) in environment {
        command.env(name, value);
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "child probe failed: {output:?}");
    std::fs::read_to_string(result_path).unwrap()
}

#[test]
fn process_env_probe_child() {
    if std::env::var_os("VOOM_PREFLIGHT_ENV_PROBE").is_none() {
        return;
    }
    let error = preflight_from_process_env().unwrap_err();
    let path = std::env::var_os("VOOM_PREFLIGHT_ENV_PROBE_OUTPUT").unwrap();
    std::fs::write(path, error.to_string()).unwrap();
}

#[cfg(unix)]
#[test]
fn preflight_rejects_non_executable_ffmpeg() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = non_executable_file(temp.path(), "ffmpeg");
    let ffprobe = stub_bin(
        temp.path(),
        "ffprobe",
        "#!/bin/sh\necho 'ffprobe version 7.0'\n",
    );

    assert!(preflight_with_paths(&ffmpeg, &ffprobe).is_err());
}

const ALL_ENCODERS: &str = concat!(
    "Encoders:\n",
    " V..... libx265 H.265 / HEVC\n",
    " V..... libsvtav1 SVT-AV1\n",
    " V..... libaom-av1 libaom AV1\n",
    " A..... aac AAC\n",
    " A..... libopus Opus\n",
    " A..... ac3 AC-3\n",
    " A..... flac FLAC\n",
    " A..... alac ALAC\n",
    " A..... eac3 E-AC-3\n",
);
const ALL_MUXERS: &str = "Muxers:\n E matroska Matroska\n E mp4 MP4\n E ogg Ogg\n";

fn fake_ffmpeg_all_encoders(dir: &Path) -> PathBuf {
    ffmpeg_stub(
        dir,
        "ffmpeg",
        "ffmpeg version 7.0",
        ALL_ENCODERS,
        ALL_MUXERS,
    )
}

fn fake_ffmpeg_without(dir: &Path, missing_encoder: &str) -> PathBuf {
    let encoders = ALL_ENCODERS
        .lines()
        .filter(|line| line.split_whitespace().nth(1) != Some(missing_encoder))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    ffmpeg_stub(dir, "ffmpeg", "ffmpeg version 7.0", &encoders, ALL_MUXERS)
}

fn fake_ffprobe(dir: &Path) -> PathBuf {
    stub_bin(dir, "ffprobe", "#!/bin/sh\necho 'ffprobe version 7.0'\n")
}

#[test]
fn preflight_detects_all_three_video_encoders() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
    let ffprobe = fake_ffprobe(temp.path());

    let report = preflight_with_paths(&ffmpeg, &ffprobe).unwrap();
    assert!(report.has_encoder("libx265"), "missing libx265");
    assert!(report.has_encoder("libsvtav1"), "missing libsvtav1");
    assert!(report.has_encoder("libaom-av1"), "missing libaom-av1");
    assert!(report.has_muxer("mp4"), "missing mp4 muxer");
}

#[test]
fn failed_pcm_help_remains_observable_without_failing_native_preflight() {
    const CHILD: &str = "VOOM_TEST_FAILED_PCM_HELP_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let temp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
        let script = std::fs::read_to_string(&ffmpeg).unwrap().replace(
            "  *) exit 2 ;;",
            "  *) echo 'mux help fixture failure' >&2; exit 23 ;;",
        );
        voom_test_support::executable::write_executable(&ffmpeg, &script).unwrap();
        let report = preflight_with_paths(&ffmpeg, &fake_ffprobe(temp.path())).unwrap();
        assert!(!report.pcm_wavex);
        assert!(report.has_encoder("libx265"));
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "preflight::tests::failed_pcm_help_remains_observable_without_failing_native_preflight",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("muxer=matroska"), "{stderr}");
    assert!(stderr.contains("status 23"), "{stderr}");
    assert!(stderr.contains("mux help fixture failure"), "{stderr}");
}

#[test]
fn preflight_rejects_missing_libsvtav1() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg_without(temp.path(), "libsvtav1");
    let ffprobe = fake_ffprobe(temp.path());

    let err = preflight_with_paths(&ffmpeg, &ffprobe);
    assert!(err.is_err(), "expected error when libsvtav1 is missing");
}

#[test]
fn preflight_succeeds_without_libaom_av1() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg_without(temp.path(), "libaom-av1");
    let ffprobe = fake_ffprobe(temp.path());

    let preflight = preflight_with_paths(&ffmpeg, &ffprobe).unwrap();

    assert!(
        preflight.libaom_encoder.is_empty(),
        "absent libaom-av1 must leave the encoder field empty"
    );
    assert!(
        !preflight.has_encoder("libaom-av1"),
        "has_encoder must report libaom-av1 unavailable when absent"
    );
    assert!(
        preflight.has_encoder("libsvtav1"),
        "libsvtav1 stays required"
    );
    assert!(preflight.has_encoder("libx265"), "libx265 stays required");
}

#[test]
fn preflight_rejects_encoder_list_without_libx265() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = ffmpeg_stub(
        temp.path(),
        "ffmpeg",
        "ffmpeg version 7.0",
        "Encoders:\n V..... h264 encoder\n",
        ALL_MUXERS,
    );
    let ffprobe = stub_bin(
        temp.path(),
        "ffprobe",
        "#!/bin/sh\necho 'ffprobe version 7.0'\n",
    );

    assert!(preflight_with_paths(&ffmpeg, &ffprobe).is_err());
}

#[test]
fn preflight_accepts_encoder_list_containing_all_required() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
    let ffprobe = fake_ffprobe(temp.path());

    let preflight = preflight_with_paths(&ffmpeg, &ffprobe).unwrap();

    assert_eq!(preflight.ffmpeg_path, ffmpeg);
    assert_eq!(preflight.ffprobe_path, ffprobe);
    assert_eq!(preflight.ffmpeg_version, "ffmpeg version 7.0");
    assert_eq!(preflight.ffprobe_version, "ffprobe version 7.0");
    assert_eq!(preflight.hevc_encoder, "libx265");
    assert_eq!(preflight.svtav1_encoder, "libsvtav1");
    assert_eq!(preflight.libaom_encoder, "libaom-av1");
}

#[test]
fn preflight_checks_aac_and_opus_encoders() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
    let ffprobe = fake_ffprobe(temp.path());

    let preflight = preflight_with_paths(&ffmpeg, &ffprobe).unwrap();

    assert_eq!(preflight.aac_encoder, "aac");
    assert_eq!(preflight.opus_encoder, "libopus");
}

#[test]
fn preflight_checks_matroska_mp4_and_ogg_muxers() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
    let ffprobe = fake_ffprobe(temp.path());

    let preflight = preflight_with_paths(&ffmpeg, &ffprobe).unwrap();

    assert_eq!(preflight.matroska_muxer, "matroska");
    assert_eq!(preflight.mp4_muxer, "mp4");
    assert_eq!(preflight.ogg_muxer, "ogg");
}

fn ffmpeg_stub(dir: &Path, name: &str, version: &str, encoders: &str, muxers: &str) -> PathBuf {
    stub_bin(
        dir,
        name,
        &format!(
            concat!(
                "#!/bin/sh\n",
                "case \"$*\" in\n",
                "  *-version*) echo '{version}' ;;\n",
                "  *-encoders*) cat <<'EOF'\n",
                "{encoders}EOF\n",
                "    ;;\n",
                "  *-muxers*) cat <<'EOF'\n",
                "{muxers}EOF\n",
                "    ;;\n",
                "  *) exit 2 ;;\n",
                "esac\n",
            ),
            version = version,
            encoders = encoders,
            muxers = muxers
        ),
    )
}

/// `command_output` pipes stdout and stderr, so it must drain them while it waits.
/// A child writing more than the OS pipe capacity blocks in `write()` until someone
/// reads, so a waiter that only polls `try_wait()` can never observe it exit — the
/// probe burns its full timeout and a healthy `ffmpeg -encoders` is reported as a
/// preflight failure. Pipe capacity is host-dependent (64 KiB by default, but as
/// little as 8 KiB under pipe-page pressure), so overshoot any plausible value.
fn stub_bin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    voom_test_support::executable::write_executable(&path, body).unwrap();
    path
}

#[cfg(unix)]
fn non_executable_file(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, "not executable").unwrap();
    path
}

#[test]
fn preflight_audio_encoders_are_optional() {
    for missing in ["aac", "libopus", "eac3", "ac3", "flac", "alac"] {
        let temp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg_without(temp.path(), missing);
        let report = preflight_with_paths(&ffmpeg, &fake_ffprobe(temp.path())).unwrap();
        assert!(!report.has_encoder(missing));
        assert!(report.has_encoder("libx265"));
        for other in ["aac", "libopus", "eac3", "ac3", "flac", "alac"] {
            assert_eq!(report.has_encoder(other), other != missing);
        }
    }
}

#[test]
fn pcm_mux_capability_requires_an_exact_boolean_option_row() {
    assert!(has_pcm_wavex_option(
        "  -pcm_wavex <boolean> E.......... retain layout"
    ));
    for help in [
        "Unknown option pcm_wavex",
        "-pcm_wavex_extra <boolean>",
        "-pcm_wavex <string>",
        "error: -pcm_wavex <boolean>",
    ] {
        assert!(!has_pcm_wavex_option(help));
    }
}

#[test]
fn synchronous_preflight_stamps_actual_caller_identity() {
    let mut command = Command::new("sh");
    command.args(["-c", "test \"$VOOM_MEDIA_CALLER_PID\" = \"$PPID\""]);
    command.env("VOOM_MEDIA_CALLER_PID", "wrong inherited identity");
    assert!(command_output(&mut command).unwrap().status.success());
}

#[test]
fn duration_mux_capability_requires_an_exact_boolean_option_row() {
    assert!(has_audio_duration_option(
        "  -preserve_audio_duration <boolean> E.......... retain timing"
    ));
    for help in [
        "Unknown option preserve_audio_duration",
        "-preserve_audio_duration_extra <boolean>",
        "-preserve_audio_duration <string>",
        "error: -preserve_audio_duration <boolean>",
    ] {
        assert!(!has_audio_duration_option(help));
    }
}

#[test]
fn pcm_help_timeout_fails_preflight_instead_of_removing_capabilities() {
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
    let script = std::fs::read_to_string(&ffmpeg)
        .unwrap()
        .replace("  *) exit 2 ;;", "  *) exec sleep 60 ;;");
    voom_test_support::executable::write_executable(&ffmpeg, &script).unwrap();
    let error = preflight_with_timeouts(
        &ffmpeg,
        &fake_ffprobe(temp.path()),
        MediaToolProfile::Native,
        Duration::from_millis(250),
        PROBE_TIMEOUT,
    )
    .unwrap_err();
    assert!(error.to_string().contains("muxer=matroska"), "{error}");
    assert!(error.to_string().contains("exceeded"), "{error}");
}

#[test]
fn mixed_tool_profiles_keep_pcm_help_policy_with_ffmpeg() {
    for (ffmpeg_profile, ffprobe_profile, fails) in [
        (MediaToolProfile::Native, MediaToolProfile::Container, false),
        (MediaToolProfile::Container, MediaToolProfile::Native, true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
        let script = std::fs::read_to_string(&ffmpeg).unwrap().replace(
            "  *) exit 2 ;;",
            "  *) echo 'engine help diagnostic' >&2; exit 23 ;;",
        );
        voom_test_support::executable::write_executable(&ffmpeg, &script).unwrap();
        let result = preflight_with_selected_paths(
            &ffmpeg,
            &fake_ffprobe(temp.path()),
            ffmpeg_profile,
            ffprobe_profile,
        );
        if fails {
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("status 23") && message.contains("engine help diagnostic"),
                "{message}"
            );
        } else {
            assert!(!result.unwrap().pcm_wavex);
        }
    }
}

#[test]
fn preflight_reports_whether_ffmpeg_can_deinterlace() {
    for (listed, found) in [
        (" T. bwdif_cuda V->V Deinterlace CUDA frames", false),
        (" TS bwdif V->V Deinterlace the input image.", true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg_all_encoders(temp.path());
        let script = std::fs::read_to_string(&ffmpeg).unwrap().replace(
            "  *) exit 2 ;;",
            &format!("  *-filters*) echo '{listed}' ;;\n  *) exit 2 ;;"),
        );
        voom_test_support::executable::write_executable(&ffmpeg, &script).unwrap();
        let report = preflight_with_paths(&ffmpeg, &fake_ffprobe(temp.path())).unwrap();
        assert_eq!(report.deinterlace_filter, found, "{listed}");
    }
}
