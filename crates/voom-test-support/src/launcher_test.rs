use super::*;

#[test]
fn waits_cover_every_enclosed_launcher_command() {
    assert_eq!(LAUNCHER_COMMAND_TIMEOUT, Duration::from_secs(90));
    assert_eq!(
        WORKER_PREFLIGHT_TIMEOUT,
        LAUNCHER_COMMAND_TIMEOUT * 5 + Duration::from_secs(15)
    );
    assert_eq!(AUDIO_OPERATION_TIMEOUT, LAUNCHER_COMMAND_TIMEOUT * 8);
}

#[test]
fn container_harness_readiness_outlasts_production_preflight_and_coordination() {
    use voom_worker_protocol::startup::{MediaToolProfile, ffmpeg_startup_timeout};
    let production = ffmpeg_startup_timeout(
        MediaToolProfile::Container,
        MediaToolProfile::Container,
        Duration::from_secs(10),
    );
    assert!(
        WORKER_PREFLIGHT_TIMEOUT > production,
        "a test harness must let the supervisor report its startup diagnostic"
    );
}
