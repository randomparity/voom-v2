//! Notices a tool that no longer works (ADR 0179).

use tokio::time::{Duration, sleep};
use voom_worker_protocol::MediaTool;

/// A tool that did almost nothing for this long is frozen.
pub(crate) const FROZEN_AFTER: Duration = Duration::from_mins(10);

/// Two seconds of processor time in ten minutes. A frozen `FFmpeg` needs up to 0.4 seconds.
const LEAST_TIME_PER_LIMIT: u32 = 300;

/// A copy from slow storage uses hardly any processor time, but it moves data. The status line of a
/// frozen `FFmpeg` is about 250 bytes per second.
const LEAST_BYTES_PER_SECOND: u64 = 2000;

const CHECKS_PER_LIMIT: u32 = 20;

/// Ends when the tool with this process id has not worked for `limit`. It never ends when the
/// process cannot be observed or is only a wrapper that started the tool elsewhere.
pub(super) async fn frozen(pid: Option<u32>, tool: MediaTool, limit: Duration) {
    let Some(pid) = pid else {
        return std::future::pending().await;
    };
    let mut watch = Watch::new(limit);
    loop {
        sleep(limit / CHECKS_PER_LIMIT).await;
        if watch.is_frozen(work_done(pid, tool)) {
            return;
        }
    }
}

/// What a process has done since it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Work {
    processor_time: Duration,
    /// Read and written.
    bytes: u64,
}

struct Watch {
    limit: Duration,
    /// The state when the tool last did a noticeable amount of work.
    before: Option<Work>,
    /// Checks without such work since then. The clock would also count time in which the worker
    /// itself was paused.
    quiet_checks: u32,
}

impl Watch {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            before: None,
            quiet_checks: 0,
        }
    }

    fn is_frozen(&mut self, now: Option<Work>) -> bool {
        if let (Some(now), Some(before)) = (now, self.before)
            && !self.has_worked(before, now)
        {
            self.quiet_checks += 1;
            return self.quiet_checks >= CHECKS_PER_LIMIT;
        }
        self.before = now;
        self.quiet_checks = 0;
        false
    }

    fn has_worked(&self, before: Work, now: Work) -> bool {
        let time = now.processor_time.saturating_sub(before.processor_time);
        let bytes = now.bytes.saturating_sub(before.bytes);
        time >= self.limit / LEAST_TIME_PER_LIMIT
            || u128::from(bytes) * 1000
                >= u128::from(LEAST_BYTES_PER_SECOND) * self.limit.as_millis()
    }
}

/// None when the process does not run the tool itself, because a script that waits for a container
/// does nothing however busy the tool is, and when it is paused or waits for storage.
#[cfg(target_os = "linux")]
fn work_done(pid: u32, tool: MediaTool) -> Option<Work> {
    let program = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    if !runs_tool(&program, tool) {
        return None;
    }
    let read = |name| std::fs::read_to_string(format!("/proc/{pid}/{name}")).ok();
    if any_thread_waits(std::path::Path::new(&format!("/proc/{pid}/task")))? {
        return None;
    }
    Some(Work {
        processor_time: processor_time(&read("stat")?)?,
        bytes: bytes_moved(&read("io")?)?,
    })
}

/// Other systems do not show how much data a process moves. A slow copy would look frozen there, so
/// nothing is judged.
#[cfg(not(target_os = "linux"))]
fn work_done(_pid: u32, _tool: MediaTool) -> Option<Work> {
    None
}

#[cfg(any(test, target_os = "linux"))]
fn runs_tool(program: &std::path::Path, tool: MediaTool) -> bool {
    program
        .file_name()
        .is_some_and(|name| name.to_string_lossy().contains(tool.as_str()))
}

/// Whether a thread is paused or waits for storage, for example to write out a finished file.
/// `FFmpeg` reads and writes files on several threads. `tasks` has a folder for each of them.
#[cfg(any(test, target_os = "linux"))]
fn any_thread_waits(tasks: &std::path::Path) -> Option<bool> {
    for thread in std::fs::read_dir(tasks).ok()? {
        let thread = thread.ok()?.path();
        // A thread can end while the others are looked at.
        let read = |name| std::fs::read_to_string(thread.join(name)).unwrap_or_default();
        if is_paused_or_blocked(&read("stat")) || read("wchan") == FUSE_WAIT {
            return Some(true);
        }
    }
    Some(false)
}

/// The kernel function in which a thread waits for a FUSE file system, such as an rclone mount. When
/// it opens, writes to or closes a file there, its state can be that of any other sleeping thread.
#[cfg(any(test, target_os = "linux"))]
const FUSE_WAIT: &str = "request_wait_answer";

#[cfg(any(test, target_os = "linux"))]
fn is_paused_or_blocked(stat: &str) -> bool {
    after_name(stat)
        .and_then(|mut fields| fields.next())
        .is_some_and(|state| matches!(state, "D" | "T" | "t"))
}

/// The fields of a `stat` file from the state on. The name before it can contain spaces and brackets.
#[cfg(any(test, target_os = "linux"))]
fn after_name(stat: &str) -> Option<std::str::SplitWhitespace<'_>> {
    Some(stat.rsplit_once(')')?.1.split_whitespace())
}

/// User and system time in `/proc/<pid>/stat`, which counts in hundredths of a second.
#[cfg(any(test, target_os = "linux"))]
fn processor_time(stat: &str) -> Option<Duration> {
    let mut fields = after_name(stat)?.skip(11);
    let mut next = || fields.next()?.parse::<u64>().ok();
    Some(Duration::from_millis((next()? + next()?) * 10))
}

/// All bytes read and written in `/proc/<pid>/io`, also from and to pipes.
#[cfg(any(test, target_os = "linux"))]
fn bytes_moved(io: &str) -> Option<u64> {
    let field = |name| {
        io.lines()
            .find_map(|line| line.strip_prefix(name))?
            .trim()
            .parse::<u64>()
            .ok()
    };
    Some(field("rchar:")? + field("wchar:")?)
}

#[cfg(test)]
#[path = "frozen_test.rs"]
mod tests;
