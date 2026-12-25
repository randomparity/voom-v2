use std::path::Path;

use super::*;

const LIMIT: Duration = Duration::from_mins(10);

/// The number of the check, one every 30 seconds for an hour, at which the tool counts as frozen.
/// `work` gives the milliseconds of processor time and the bytes at each check.
fn frozen_at(work: impl Fn(u64) -> Option<(u64, u64)>) -> Option<u64> {
    let mut watch = Watch::new(LIMIT);
    (1..=120).find(|check| {
        watch.is_frozen(work(*check).map(|(millis, bytes)| Work {
            processor_time: Duration::from_millis(millis),
            bytes,
        }))
    })
}

#[test]
fn a_tool_that_does_not_work_is_frozen_after_the_limit() {
    // The first check only notes what was done so far.
    assert_eq!(frozen_at(|_| Some((90_000, 5_000_000))), Some(21));
    // What a frozen FFmpeg does for its status line, with a GPU.
    assert_eq!(
        frozen_at(|check| Some((check * 21, check * 7_500))),
        Some(21)
    );
}

#[test]
fn a_tool_that_works_slowly_is_not_frozen() {
    assert_eq!(frozen_at(|check| Some((check * 150, 0))), None);
    // A copy from slow storage.
    assert_eq!(frozen_at(|check| Some((0, check * 100_000))), None);
}

#[test]
fn a_tool_that_freezes_later_is_frozen_after_the_limit() {
    let work = |check: u64| Some((check.min(40) * 30_000, 0));
    assert_eq!(frozen_at(work), Some(60));
}

#[test]
fn a_process_that_cannot_be_observed_or_is_paused_is_not_frozen() {
    assert_eq!(frozen_at(|_| None), None);
    // Paused for a while: the time starts again.
    let work = |check| (check != 15).then_some((90_000, 0));
    assert_eq!(frozen_at(work), Some(36));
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

#[test]
fn processor_time_is_read_after_the_program_name() {
    let stat = "42 (ff) mpeg 1) S 1 42 42 0 -1 4194304 100 0 0 0 250 50 7 7 20 0 9 0 500";
    assert_eq!(processor_time(stat), Some(Duration::from_secs(3)));
    assert_eq!(processor_time("42 (ffmpeg) S 1"), None);
}

#[test]
fn a_wait_for_storage_is_noticed_on_every_thread() {
    // The state and the kernel function of one of three threads. It takes each place once, because
    // the order in which a file system lists them is not fixed.
    let waits = |state: &str, function: &str| {
        [0, 1, 2].map(|place| {
            let tasks = tempfile::tempdir().unwrap();
            let mut threads = [("S", "futex_do_wait"); 3];
            threads[place] = (state, function);
            for (id, (state, function)) in threads.iter().enumerate() {
                let thread = tasks.path().join(id.to_string());
                std::fs::create_dir(&thread).unwrap();
                let stat = format!("{id} (ff) D 1) {state} 1 42");
                std::fs::write(thread.join("stat"), stat).unwrap();
                std::fs::write(thread.join("wchan"), function).unwrap();
            }
            // A thread that ended meanwhile.
            std::fs::create_dir(tasks.path().join("3")).unwrap();
            any_thread_waits(tasks.path())
        })
    };

    assert_eq!(waits("R", "0"), [Some(false); 3]);
    assert_eq!(waits("D", "folio_wait_bit_common"), [Some(true); 3]);
    assert_eq!(waits("T", "do_signal_stop"), [Some(true); 3]);
    assert_eq!(waits("t", "ptrace_stop"), [Some(true); 3]);
    assert_eq!(waits("S", "request_wait_answer"), [Some(true); 3]);
}

#[test]
fn read_and_written_bytes_are_added() {
    let io = "rchar: 1000\nwchar: 200\nsyscr: 3\nsyscw: 4\nread_bytes: 5\nwrite_bytes: 6\n";
    assert_eq!(bytes_moved(io), Some(1200));
    assert_eq!(bytes_moved("rchar: 1000\n"), None);
}

/// This program is called `voom_ffmpeg_worker-…`, so it passes for `ffmpeg` but not for `ffprobe`.
#[cfg(target_os = "linux")]
#[test]
fn a_real_process_is_observed_only_as_the_tool_it_runs() {
    // Another test can wait for storage at this moment.
    let work = std::iter::repeat_with(|| work_done(std::process::id(), MediaTool::Ffmpeg));
    assert!(work.flatten().next().unwrap().bytes > 0);
    assert_eq!(work_done(std::process::id(), MediaTool::Ffprobe), None);
}
