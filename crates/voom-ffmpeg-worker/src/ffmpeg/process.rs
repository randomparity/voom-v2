use std::path::Path;
use std::process::{Output, Stdio};

use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::time::{Duration, timeout};
use voom_worker_protocol::{MediaTool, ToolRunPurpose, bounded_error_diagnostic};

use super::frozen::frozen;
use super::{FfmpegConfig, FfmpegError};

/// Diagnostics that mean the *input bytes* are structurally unusable regardless
/// of the ffmpeg build — a permanent `FailureClass::MalformedMedia`, not a
/// transient tool failure. Deliberately narrow (precision over recall): a missed
/// signature degrades to the pre-existing retriable `FfmpegFailed`/`FfprobeFailed`
/// mapping, whereas a false positive would wrongly condemn a transient failure.
/// See `docs/adr/0024`. Kept in sync with the ffprobe worker's copy.
fn is_malformed_media_stderr(stderr: &str) -> bool {
    const SIGNATURES: [&str; 4] = [
        "invalid data found when processing input",
        "moov atom not found",
        "error opening input",
        "header missing",
    ];
    let lowered = stderr.to_ascii_lowercase();
    SIGNATURES
        .iter()
        .any(|signature| lowered.contains(signature))
}

/// The messages of a tool that report a fault of the media in `path`, which it read to the end.
///
/// `FFmpeg` 8.0 to 8.0.3 give an empty packet to the Opus parser at the end of a Matroska or `WebM`
/// file, and so print one error for each Opus track of a sound file (#1358). A damaged packet has the
/// same message, so there is at least one more of them then. In other formats each one means damage.
pub(super) async fn error_lines<'a>(
    config: &FfmpegConfig,
    messages: &'a str,
    version: Option<&str>,
    path: &Path,
) -> Vec<&'a str> {
    let is_opus = |line: &str| {
        line.starts_with("[opus @ 0x") && line.ends_with("] Error parsing Opus packet header.")
    };
    let mut lines: Vec<_> = messages
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if ends_opus_with_an_error(version) && lines.iter().any(|line| is_opus(line)) {
        let mut excused = opus_tracks_in_matroska(config, path).await;
        lines.retain(|line| {
            let excuse = excused > 0 && is_opus(line);
            excused -= usize::from(excuse);
            !excuse
        });
    }
    lines
}

fn ends_opus_with_an_error(version: Option<&str>) -> bool {
    let number = version
        .and_then(|version| version.split_once(" version "))
        .map(|(_, number)| number.trim_start_matches('n'))
        .and_then(|number| {
            number
                .split(|character: char| character != '.' && !character.is_ascii_digit())
                .next()
        });
    matches!(number, Some("8.0" | "8.0.1" | "8.0.2" | "8.0.3"))
}

/// Zero for another format, and for a file that cannot be read.
async fn opus_tracks_in_matroska(config: &FfmpegConfig, path: &Path) -> usize {
    let mut command = Command::new(&config.ffprobe_path);
    command
        .args(["-v", "error", "-show_entries"])
        .args(["format=format_name:stream=codec_name"])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(path)
        .kill_on_drop(true);
    let failed = FfmpegError::FfprobeFailed;
    let (purpose, tool) = (ToolRunPurpose::Probe, MediaTool::Ffprobe);
    let Ok(output) = recorded_output(config, &mut command, purpose, tool, failed).await else {
        return 0;
    };
    let facts = String::from_utf8_lossy(&output.stdout);
    let is_matroska = facts
        .lines()
        .any(|line| line.starts_with("format_name=matroska"));
    if !(output.status.success() && is_matroska) {
        return 0;
    }
    let is_opus = |line: &&str| *line == "codec_name=opus";
    facts.lines().filter(is_opus).count()
}

/// Classify an unsuccessful process exit. A signal kill is [`FfmpegError::Crashed`].
/// A structural-input-fault stderr on a real exit is a permanent
/// [`FfmpegError::MalformedMedia`]; anything else takes the caller's transient constructor
/// (`FfmpegFailed`/`FfprobeFailed`).
pub(super) fn classify_process_failure(
    tool: MediaTool,
    output: &std::process::Output,
    transient: impl Fn(String) -> FfmpegError,
) -> FfmpegError {
    let message = command_error(tool, output);
    if output.status.code().is_none() {
        return FfmpegError::Crashed(message);
    }
    if is_malformed_media_stderr(&String::from_utf8_lossy(&output.stderr)) {
        return FfmpegError::MalformedMedia(message);
    }
    transient(message)
}

pub(super) fn is_text_file_busy(err: &std::io::Error) -> bool {
    // ETXTBSY: attempted to exec a file currently open for writing. Transient in
    // a multithreaded process when a sibling thread's fork briefly inherited a
    // writable fd to a freshly written executable; it clears once that child
    // exec()s. 26 on Linux and macOS.
    const ETXTBSY: i32 = 26;
    err.raw_os_error() == Some(ETXTBSY)
}

/// Starts `command` with captured output, retrying a bounded number of times on ETXTBSY
/// with a short backoff. See [`is_text_file_busy`] for why the condition is
/// transient. A real ffmpeg binary is never rewritten, so this only fires in
/// tests that stub the executable.
async fn spawn_retrying_etxtbsy(command: &mut Command) -> std::io::Result<Child> {
    const MAX_ATTEMPTS: u32 = 5;
    command.env("VOOM_MEDIA_CALLER_PID", std::process::id().to_string());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match command.spawn() {
            Err(err) if is_text_file_busy(&err) && attempt < MAX_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(10 * u64::from(attempt))).await;
            }
            other => return other,
        }
    }
}

/// Runs one tool under the process timeout and reports it (ADR 0167). A frozen tool is stopped
/// earlier (ADR 0179).
pub(super) async fn recorded_output(
    config: &FfmpegConfig,
    command: &mut Command,
    purpose: ToolRunPurpose,
    tool: MediaTool,
    failed: impl Fn(String) -> FfmpegError,
) -> Result<Output, FfmpegError> {
    let collect = Child::wait_with_output;
    recorded(config, command, purpose, tool, failed, collect).await
}

/// Runs `FFmpeg` like [`recorded_output`], but hands each line of its output to `add` instead of
/// keeping it. A listing of a long film can be larger than the film's audio.
pub(super) async fn recorded_lines(
    config: &FfmpegConfig,
    mut command: Command,
    purpose: ToolRunPurpose,
    mut add: impl FnMut(&str),
) -> Result<Output, FfmpegError> {
    let collect = |mut child: Child| async move {
        let mut lines = child.stdout.take().map(|out| BufReader::new(out).lines());
        let mut messages = child.stderr.take();
        let mut stderr = Vec::new();
        tokio::try_join!(
            async {
                while let Some(lines) = &mut lines
                    && let Some(line) = lines.next_line().await?
                {
                    add(&line);
                }
                Ok::<_, std::io::Error>(())
            },
            async {
                if let Some(messages) = &mut messages {
                    messages.read_to_end(&mut stderr).await?;
                }
                Ok(())
            },
        )?;
        Ok(Output {
            status: child.wait().await?,
            stdout: Vec::new(),
            stderr,
        })
    };
    let failed = FfmpegError::FfmpegFailed;
    recorded(
        config,
        &mut command,
        purpose,
        MediaTool::Ffmpeg,
        failed,
        collect,
    )
    .await
}

async fn recorded<F: Future<Output = std::io::Result<Output>>>(
    config: &FfmpegConfig,
    command: &mut Command,
    purpose: ToolRunPurpose,
    tool: MediaTool,
    failed: impl Fn(String) -> FfmpegError,
    collect: impl FnOnce(Child) -> F,
) -> Result<Output, FfmpegError> {
    let version = match tool {
        MediaTool::Ffmpeg => Some(config.provider_version.as_str()),
        MediaTool::Ffprobe | MediaTool::Mkvmerge => config.ffprobe_version.as_deref(),
    };
    let run = config
        .tool_runs
        .start(command.as_std(), purpose, tool, version)
        .map_err(|err| FfmpegError::RequestRejected(err.to_string()))?;
    let work = async {
        let child = match spawn_retrying_etxtbsy(command).await {
            Ok(child) => child,
            Err(err) => return Some(Err(err)),
        };
        let pid = child.id();
        tokio::select! {
            output = collect(child) => Some(output),
            () = frozen(pid, tool, config.frozen_after) => None,
        }
    };
    // Leaving `work` without an output drops the process, which ends it.
    let message = match timeout(config.process_timeout, work).await {
        Ok(Some(output)) => {
            run.output(&output);
            return output.map_err(|err| failed(err.to_string()));
        }
        Ok(None) => format!(
            "{} froze: it did almost nothing for {} minutes",
            tool.as_str(),
            config.frozen_after.as_secs() / 60
        ),
        Err(_) => format!("{} timed out", tool.as_str()),
    };
    run.failed(&message);
    Err(failed(message))
}

pub(super) async fn run_ffmpeg_command(
    config: &FfmpegConfig,
    mut command: Command,
    purpose: ToolRunPurpose,
) -> Result<std::process::Output, FfmpegError> {
    let process_output = recorded_output(
        config,
        &mut command,
        purpose,
        MediaTool::Ffmpeg,
        FfmpegError::FfmpegFailed,
    )
    .await?;
    if !process_output.status.success() {
        return Err(classify_process_failure(
            MediaTool::Ffmpeg,
            &process_output,
            FfmpegError::FfmpegFailed,
        ));
    }
    Ok(process_output)
}

pub(super) fn command_error(tool: MediaTool, output: &std::process::Output) -> String {
    format!("{}: {}", tool.exit_text(output.status), diagnostic(output))
}

pub(super) fn diagnostic(output: &std::process::Output) -> String {
    bounded_error_diagnostic(&shorten_long_lines(&format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// Cut the middle out of each long line, so `FFmpeg`'s multi-kilobyte pixel-format lists do
/// not push the lines naming the cause out of the bounded diagnostic. The end stays because
/// `FFmpeg` writes the cause after a path. A carriage return also ends a line: `FFmpeg` ends progress updates with one and may write an error straight after.
fn shorten_long_lines(diagnostic: &str) -> String {
    const HEAD_BYTES: usize = 200;
    const TAIL_BYTES: usize = 200;
    let mut shortened = String::with_capacity(diagnostic.len());
    for line in diagnostic.split_inclusive(['\n', '\r']) {
        let text = line.trim_end_matches(['\n', '\r']);
        if text.len() <= HEAD_BYTES + TAIL_BYTES {
            shortened.push_str(line);
            continue;
        }
        let head = text.floor_char_boundary(HEAD_BYTES);
        let tail = text.ceil_char_boundary(text.len() - TAIL_BYTES);
        shortened.extend([
            &text[..head],
            &format!(" [{} bytes omitted] ", tail - head),
            &line[tail..],
        ]);
    }
    shortened
}

#[cfg(test)]
#[path = "process_test.rs"]
mod tests;
