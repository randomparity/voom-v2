//! Notices a tool that no longer works (ADR 0179).

use tokio::time::{Duration, Instant, sleep};
use voom_worker_protocol::MediaTool;

/// A tool that used almost no processor time for this long is frozen.
pub(crate) const FROZEN_AFTER: Duration = Duration::from_mins(10);

/// Half a second in ten minutes. `FFmpeg` needs less than a tenth of a second for its status line
/// while it is frozen, and half a second to copy a stream at only 0.6 MB per second.
const LEAST_WORK_PER_LIMIT: u32 = 1200;

const CHECKS_PER_LIMIT: u32 = 20;

/// Ends when the tool with this process id has not worked for `limit`. It never ends when the
/// process cannot be observed or is only a wrapper that started the tool elsewhere.
pub(super) async fn frozen(pid: Option<u32>, tool: MediaTool, limit: Duration) {
    let Some(pid) = pid else {
        return std::future::pending().await;
    };
    let mut watch = Watch::new(limit, Instant::now());
    loop {
        sleep(limit / CHECKS_PER_LIMIT).await;
        if watch.is_frozen(Instant::now(), processor_time(pid, tool).await) {
            return;
        }
    }
}

struct Watch {
    limit: Duration,
    /// When the tool last did a noticeable amount of work, and its processor time then.
    worked: (Instant, Option<Duration>),
}

impl Watch {
    fn new(limit: Duration, now: Instant) -> Self {
        Self {
            limit,
            worked: (now, None),
        }
    }

    fn is_frozen(&mut self, now: Instant, used: Option<Duration>) -> bool {
        if let (Some(used), Some(before)) = (used, self.worked.1)
            && used.saturating_sub(before) < self.limit / LEAST_WORK_PER_LIMIT
        {
            return now.duration_since(self.worked.0) >= self.limit;
        }
        self.worked = (now, used);
        false
    }
}

/// The processor time of all threads of the process. None when the process does not run the tool
/// itself: a script that waits for a container uses none, however busy the tool is.
#[cfg(target_os = "linux")]
#[expect(clippy::unused_async, reason = "other systems have to ask a program")]
async fn processor_time(pid: u32, tool: MediaTool) -> Option<Duration> {
    let program = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    if !runs_tool(&program, tool) {
        return None;
    }
    stat_time(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

#[cfg(not(target_os = "linux"))]
async fn processor_time(pid: u32, tool: MediaTool) -> Option<Duration> {
    let output = tokio::process::Command::new("ps")
        .args(["-o", "time=,comm=", "-p", &pid.to_string()])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let line = String::from_utf8(output.stdout).ok()?;
    let (time, program) = line.trim().split_once(char::is_whitespace)?;
    if !runs_tool(std::path::Path::new(program.trim()), tool) {
        return None;
    }
    ps_time(time)
}

fn runs_tool(program: &std::path::Path, tool: MediaTool) -> bool {
    program
        .file_name()
        .is_some_and(|name| name.to_string_lossy().contains(tool.as_str()))
}

/// User and system time in `/proc/<pid>/stat`, which counts in hundredths of a second.
#[cfg(target_os = "linux")]
fn stat_time(stat: &str) -> Option<Duration> {
    // The name of the program can contain spaces and brackets.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let mut next = || fields.next()?.parse::<u64>().ok();
    Some(Duration::from_millis((next()? + next()?) * 10))
}

/// The time format of `ps`: `[hours:]minutes:seconds.hundredths`.
#[cfg(any(test, not(target_os = "linux")))]
fn ps_time(text: &str) -> Option<Duration> {
    let seconds = text.split(':').try_fold(0.0, |sum, part| {
        Some(sum * 60.0 + part.parse::<f64>().ok()?)
    })?;
    Duration::try_from_secs_f64(seconds).ok()
}

#[cfg(test)]
#[path = "frozen_test.rs"]
mod tests;
