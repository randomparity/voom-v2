use super::*;
use std::time::Duration;

#[test]
fn ffprobe_supervisor_budget_outlasts_the_version_probe() {
    assert!(
        FFPROBE_STARTUP_TIMEOUT > FFPROBE_VERSION_TIMEOUT,
        "supervisor budget {FFPROBE_STARTUP_TIMEOUT:?} must exceed version timeout \
         {FFPROBE_VERSION_TIMEOUT:?}"
    );
    assert_eq!(
        FFPROBE_STARTUP_TIMEOUT.checked_sub(FFPROBE_VERSION_TIMEOUT),
        Some(Duration::from_secs(FFPROBE_STARTUP_COORDINATION_SECONDS))
    );
}

#[test]
fn parse_integer_env_reports_variable_and_value() {
    let err = parse_integer_env(WORKER_ID_ENV, "abc".to_owned()).unwrap_err();

    assert!(matches!(
        err,
        WorkerStartupError::InvalidIntegerEnv {
            name: WORKER_ID_ENV,
            ref value,
            ..
        } if value == "abc"
    ));
    assert!(err.to_string().contains(WORKER_ID_ENV));
}

#[test]
fn parse_bind_addr_accepts_loopback_ephemeral_port() {
    let addr = parse_bind_addr(WORKER_BIND_ENV, DEFAULT_WORKER_BIND.to_owned()).unwrap();

    assert_eq!(addr.ip().to_string(), "127.0.0.1");
    assert_eq!(addr.port(), 0);
}

#[test]
fn parse_bind_addr_reports_variable_and_value() {
    let err = parse_bind_addr(WORKER_BIND_ENV, "not-an-address".to_owned()).unwrap_err();

    assert!(matches!(
        err,
        WorkerStartupError::InvalidBindAddress {
            name: WORKER_BIND_ENV,
            ref value,
            ..
        } if value == "not-an-address"
    ));
    assert!(err.to_string().contains(WORKER_BIND_ENV));
}

#[test]
fn media_profiles_enclose_container_commands_without_changing_native_bounds() {
    use MediaToolProfile::{Container, Native};
    assert_eq!(MediaToolProfile::default(), Native);
    assert_eq!(
        Native.command_timeout(Duration::from_secs(4)),
        FFPROBE_VERSION_TIMEOUT
    );
    assert_eq!(
        Container.command_timeout(Duration::from_secs(4)),
        Duration::from_secs(90)
    );
    let native = Duration::from_secs(10);
    for (ffmpeg, ffprobe, expected) in [
        (Native, Native, 10),
        (Container, Native, 380),
        (Native, Container, 155),
        (Container, Container, 455),
    ] {
        assert_eq!(
            ffmpeg_startup_timeout(ffmpeg, ffprobe, native),
            Duration::from_secs(expected)
        );
    }
    assert_eq!(ffprobe_startup_timeout(Native, native), native);
    assert_eq!(
        ffprobe_startup_timeout(Container, native),
        Duration::from_secs(95)
    );
    assert!(CONTAINER_MEDIA_COMMAND_TIMEOUT > Duration::from_mins(1));
}

#[test]
fn media_profile_parser_distinguishes_absence_from_invalid_configuration() {
    use std::ffi::OsStr;
    assert_eq!(
        MediaToolProfile::parse(None, FFPROBE_PROFILE_ENV).unwrap(),
        MediaToolProfile::Native
    );
    for (value, expected) in [
        ("native", MediaToolProfile::Native),
        ("container", MediaToolProfile::Container),
    ] {
        assert_eq!(
            MediaToolProfile::parse(Some(OsStr::new(value)), FFPROBE_PROFILE_ENV).unwrap(),
            expected
        );
    }
    for value in ["", "Container", "automatic", " container"] {
        let error =
            MediaToolProfile::parse(Some(OsStr::new(value)), FFPROBE_PROFILE_ENV).unwrap_err();
        assert!(error.to_string().contains(FFPROBE_PROFILE_ENV));
    }
}

#[cfg(unix)]
#[test]
fn media_profile_rejects_non_unicode_selectors() {
    use std::os::unix::ffi::OsStrExt;
    assert!(matches!(
        MediaToolProfile::parse(
            Some(std::ffi::OsStr::from_bytes(&[0xff])),
            FFPROBE_PROFILE_ENV
        ),
        Err(WorkerStartupError::InvalidUnicodeEnv { .. })
    ));
}
