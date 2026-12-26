use tokio::time::Duration;

use super::*;

#[test]
fn ffmpeg_config_uses_explicit_process_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let config = FfmpegConfig::new(
        dir.path().join("ffmpeg"),
        dir.path().join("ffprobe"),
        "ffmpeg version test".to_owned(),
        Duration::from_hours(1),
    );

    assert_eq!(config.process_timeout, Duration::from_hours(1));
}

#[test]
fn a_tool_gets_the_limit_again_for_every_five_minutes_of_media() {
    let config = FfmpegConfig::new(
        "ffmpeg".into(),
        "ffprobe".into(),
        "test".to_owned(),
        Duration::from_hours(2),
    );
    let hours = |length| config.for_length(length).process_timeout.as_secs() / 3600;

    assert_eq!([None, Some(0), Some(300_000)].map(hours), [2; 3]);
    assert_eq!(hours(Some(300_001)), 4);
    assert_eq!(hours(Some(2 * 60 * 60 * 1000)), 48);
    assert_eq!(hours(Some(u64::MAX)), 7 * 24);
}
