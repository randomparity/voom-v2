use std::path::Path;

use super::*;

const LIMIT: Duration = Duration::from_mins(10);

/// Checks every 30 seconds until the tool counts as frozen, for at most an hour.
fn frozen_after(used: impl Fn(Duration) -> Option<Duration>) -> Option<Duration> {
    let start = Instant::now();
    let mut watch = Watch::new(LIMIT, start);
    (1..=120)
        .map(|check| Duration::from_secs(30) * check)
        .find(|passed| watch.is_frozen(start + *passed, used(*passed)))
}

#[test]
fn a_tool_that_does_not_work_is_frozen_after_the_limit() {
    // The first check only notes what was used so far.
    let expected = Some(LIMIT + Duration::from_secs(30));
    assert_eq!(frozen_after(|_| Some(Duration::from_secs(90))), expected);
    // What a frozen FFmpeg uses for its status line.
    assert_eq!(frozen_after(|passed| Some(passed / 8000)), expected);
}

#[test]
fn a_slow_tool_is_not_frozen() {
    assert_eq!(frozen_after(|passed| Some(passed / 1000)), None);
}

#[test]
fn a_tool_that_freezes_later_is_frozen_after_the_limit() {
    let work = Duration::from_mins(20);
    assert_eq!(
        frozen_after(|passed| Some(passed.min(work))),
        Some(work + LIMIT)
    );
}

#[test]
fn a_process_that_cannot_be_observed_is_not_frozen() {
    assert_eq!(frozen_after(|_| None), None);
}

#[test]
fn only_the_tool_itself_is_observed() {
    assert!(runs_tool(Path::new("/usr/bin/ffmpeg"), MediaTool::Ffmpeg));
    assert!(runs_tool(Path::new("/opt/ffmpeg-8.1"), MediaTool::Ffmpeg));
    assert!(!runs_tool(
        Path::new("/usr/bin/python3.14"),
        MediaTool::Ffmpeg
    ));
    assert!(!runs_tool(
        Path::new("/opt/ffmpeg/python3"),
        MediaTool::Ffmpeg
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn processor_time_is_read_after_the_program_name() {
    let stat = "42 (ff) mpeg 1) S 1 42 42 0 -1 4194304 100 0 0 0 250 50 7 7 20 0 9 0 500";
    assert_eq!(stat_time(stat), Some(Duration::from_secs(3)));
    assert_eq!(stat_time("42 (ffmpeg) S 1"), None);
}

#[test]
fn the_time_format_of_ps_is_read() {
    for (text, millis) in [
        ("0:00.05", 50),
        ("12:34.50", 754_500),
        ("1:02:03.00", 3_723_000),
    ] {
        assert_eq!(ps_time(text), Some(Duration::from_millis(millis)), "{text}");
    }
    assert_eq!(ps_time("-"), None);
}
