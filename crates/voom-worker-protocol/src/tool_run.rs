//! Reports of every `FFmpeg`, `ffprobe` and `mkvmerge` process a worker runs (ADR 0167).
//!
//! The report is read from the [`Command`] that is about to run, so it cannot differ from it.

use std::fmt;
use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, ExitStatus, Output};
use std::sync::OnceLock;
use std::time::Instant;

use rand::TryRngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use voom_core::{LeaseId, NodeId, WorkerId};

use crate::{MAX_FRAME_BYTES, ProgressFrame};

/// Bytes kept from the end of a tool's log.
pub const MAX_TOOL_RUN_LOG_BYTES: usize = 4096;
/// A start report is one frame, so the encoded command must leave room for the frame around it.
const MAX_ENCODED_COMMAND_BYTES: usize = MAX_FRAME_BYTES - 4096;
/// Set by a supervisor that reads [`STARTUP_REPORT_PREFIX`] lines ahead of the ready line.
pub const STARTUP_REPORTS_ENV: &str = "VOOM_STARTUP_TOOL_RUNS";
/// Starts each startup report line on the worker's stdout.
pub const STARTUP_REPORT_PREFIX: &str = "TOOL_RUN ";
const CUDA_VISIBLE_DEVICES: &str = "CUDA_VISIBLE_DEVICES";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRunPurpose {
    /// `FFmpeg` writes a job's output.
    Encode,
    /// `mkvmerge` writes a job's output.
    Remux,
    /// `ffprobe` reads a file's facts.
    Probe,
    /// `ffprobe` adds up packet sizes for a bitrate the file does not state.
    MeasureBitrate,
    /// `ffprobe` lists audio packets to compare copied tracks.
    CompareAudio,
    /// `mkvmerge` lists a file's tracks.
    IdentifyTracks,
    ExtractCover,
    ExtractSubtitles,
    /// A worker proves its tools and hardware before it becomes ready.
    StartupCheck,
    /// `FFmpeg` tries a profile's encoder options on a short test picture (ADR 0171).
    SettingsCheck,
    /// `FFmpeg` encodes a sample of the video to find the setting for a quality target.
    Sample,
    /// `FFmpeg` looks for the repeated frames of film (ADR 0191).
    FilmCheck,
    /// `FFmpeg` compares an encode with its source.
    Score,
    /// `FFmpeg` reads a finished file or its original to the end (ADR 0183).
    Check,
    /// `FFmpeg` takes pictures of a scene for a quality report (ADR 0189).
    Pictures,
}

impl ToolRunPurpose {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Encode => "encode",
            Self::Remux => "remux",
            Self::Probe => "probe",
            Self::MeasureBitrate => "measure_bitrate",
            Self::CompareAudio => "compare_audio",
            Self::IdentifyTracks => "identify_tracks",
            Self::ExtractCover => "extract_cover",
            Self::ExtractSubtitles => "extract_subtitles",
            Self::StartupCheck => "startup_check",
            Self::SettingsCheck => "settings_check",
            Self::Sample => "sample",
            Self::FilmCheck => "film_check",
            Self::Score => "score",
            Self::Check => "check",
            Self::Pictures => "pictures",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaTool {
    Ffmpeg,
    Ffprobe,
    Mkvmerge,
}

impl MediaTool {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
            Self::Mkvmerge => "mkvmerge",
        }
    }

    /// How an unsuccessful run ended. A signal means that the tool crashed or was killed.
    #[must_use]
    pub fn exit_text(self, status: ExitStatus) -> String {
        match (status.code(), status.signal()) {
            (Some(code), _) => format!("status {code}"),
            (None, Some(signal)) => format!("{} was ended by signal {signal}", self.as_str()),
            (None, None) => format!("{} ended without a status", self.as_str()),
        }
    }
}

/// Sent when the tool is about to start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRunStart {
    pub run_id: String,
    pub purpose: ToolRunPurpose,
    pub tool: MediaTool,
    /// Absent only while a startup check is still finding the version out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
    pub program: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda_visible_devices: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
}

/// Sent when the tool ended, or when the worker gave up on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRunEnd {
    pub run_id: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Why there is no exit status: the tool did not start, or the worker stopped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    pub log_tail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ToolRunReport {
    Started(ToolRunStart),
    Ended(ToolRunEnd),
}

impl ToolRunReport {
    #[must_use]
    pub fn run_id(&self) -> &str {
        match self {
            Self::Started(start) => &start.run_id,
            Self::Ended(end) => &end.run_id,
        }
    }
}

/// One report as a node agent passes it on to the control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeToolRun {
    pub worker_id: WorkerId,
    /// Absent for a startup check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<LeaseId>,
    /// The file a scan was reading, relative to the scanned root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_path: Option<String>,
    pub report: ToolRunReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRunBatch {
    pub node_id: NodeId,
    pub runs: Vec<NodeToolRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRunBatchOutcome {
    pub recorded: usize,
}

/// Where a worker sends its reports. The default sends them nowhere.
#[derive(Clone, Default)]
pub struct ToolRunRecorder {
    sink: Option<Sink>,
    /// Report a run only when it does not succeed.
    only_failures: bool,
}

#[derive(Clone)]
enum Sink {
    Channel(UnboundedSender<ToolRunReport>),
    Stdout,
}

impl fmt::Debug for ToolRunRecorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match &self.sink {
            None => "ToolRunRecorder(off)",
            Some(Sink::Channel(_)) => "ToolRunRecorder(channel)",
            Some(Sink::Stdout) => "ToolRunRecorder(stdout)",
        })
    }
}

/// Worker configurations compare by what they run, not by where they report it.
impl PartialEq for ToolRunRecorder {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for ToolRunRecorder {}

impl ToolRunRecorder {
    /// A recorder for one operation, and the reports it makes.
    #[must_use]
    pub fn channel() -> (Self, ToolRunReports) {
        let (sender, receiver) = unbounded_channel();
        let recorder = Self {
            sink: Some(Sink::Channel(sender)),
            only_failures: false,
        };
        (recorder, ToolRunReports(receiver))
    }

    /// The same recorder for runs that repeat a reported one with another position in the file.
    /// It reports such a run only when it does not succeed.
    #[must_use]
    pub fn only_failures(&self) -> Self {
        Self {
            sink: self.sink.clone(),
            only_failures: true,
        }
    }

    /// Report that `command` is about to start.
    ///
    /// # Errors
    ///
    /// `InvalidInput` when the command is too long to report. It must not run then, because
    /// nothing would say what ran.
    pub fn start(
        &self,
        command: &Command,
        purpose: ToolRunPurpose,
        tool: MediaTool,
        tool_version: Option<&str>,
    ) -> io::Result<ActiveToolRun> {
        let mut run_id = [0_u8; 16];
        OsRng
            .try_fill_bytes(&mut run_id)
            .map_err(io::Error::other)?;
        let run_id = hex::encode(run_id);
        let mut unreported = None;
        if self.sink.is_some() {
            let start = ToolRunStart {
                run_id: run_id.clone(),
                purpose,
                tool,
                tool_version: tool_version.map(str::to_owned),
                program: command.get_program().to_string_lossy().into_owned(),
                args: command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect(),
                cuda_visible_devices: cuda_visible_devices(command),
                started_at: OffsetDateTime::now_utc(),
            };
            let encoded = serde_json::to_vec(&start)?.len();
            if encoded > MAX_ENCODED_COMMAND_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "the {} command takes {encoded} bytes to record; the limit is \
                         {MAX_ENCODED_COMMAND_BYTES}",
                        tool.as_str()
                    ),
                ));
            }
            if self.only_failures {
                unreported = Some(start);
            } else {
                self.send(ToolRunReport::Started(start));
            }
        }
        Ok(ActiveToolRun {
            recorder: self.clone(),
            unreported,
            run_id,
            started: Instant::now(),
            ended: false,
        })
    }

    #[expect(
        clippy::print_stdout,
        reason = "stdout carries a worker's startup messages to its supervisor"
    )]
    fn send(&self, report: ToolRunReport) {
        match &self.sink {
            None => {}
            // The reader is gone only when the caller has dropped the operation.
            Some(Sink::Channel(sender)) => drop(sender.send(report)),
            Some(Sink::Stdout) => match serde_json::to_string(&report) {
                Ok(line) => println!("{STARTUP_REPORT_PREFIX}{line}"),
                Err(error) => println!("{STARTUP_REPORT_PREFIX}unreadable: {error}"),
            },
        }
    }
}

/// The setting on the command wins over the one the worker inherited.
fn cuda_visible_devices(command: &Command) -> Option<String> {
    let set_here = command
        .get_envs()
        .find(|(name, _)| *name == CUDA_VISIBLE_DEVICES)
        .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string));
    set_here
        .unwrap_or_else(|| std::env::var_os(CUDA_VISIBLE_DEVICES))
        .map(|value| value.to_string_lossy().into_owned())
}

/// Reports a worker's startup checks on stdout when its supervisor reads them.
#[must_use]
pub fn startup_recorder() -> &'static ToolRunRecorder {
    static RECORDER: OnceLock<ToolRunRecorder> = OnceLock::new();
    RECORDER.get_or_init(|| ToolRunRecorder {
        sink: std::env::var_os(STARTUP_REPORTS_ENV).map(|_| Sink::Stdout),
        only_failures: false,
    })
}

/// Read one line a worker printed ahead of its ready line. `None` means it is not a report.
///
/// # Errors
///
/// The report cannot be read.
pub fn parse_startup_report(line: &str) -> Result<Option<ToolRunReport>, serde_json::Error> {
    line.strip_prefix(STARTUP_REPORT_PREFIX)
        .map(|report| serde_json::from_str(report.trim_end()))
        .transpose()
}

/// A tool that is running. Dropping it reports that the worker stopped waiting for it.
#[derive(Debug)]
#[must_use = "dropping it reports the run as stopped"]
pub struct ActiveToolRun {
    recorder: ToolRunRecorder,
    /// The start of a run that is reported only when it does not succeed.
    unreported: Option<ToolRunStart>,
    run_id: String,
    started: Instant,
    ended: bool,
}

impl ActiveToolRun {
    /// Report the exit status and the end of `log`.
    pub fn exited(mut self, status: ExitStatus, log: &[u8]) {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        self.end(status.code(), signal, None, log);
    }

    /// Report that the tool gave no exit status, and why.
    pub fn failed(self, reason: &str) {
        self.stopped(reason, &[]);
    }

    /// Report that the worker ended the tool, why, and what it had logged.
    pub fn stopped(mut self, reason: &str, log: &[u8]) {
        self.end(None, None, Some(reason), log);
    }

    /// Report a finished process whose log is on stderr, or why there is none.
    pub fn output(self, result: &io::Result<Output>) {
        match result {
            Ok(output) => self.exited(output.status, &output.stderr),
            Err(error) => self.failed(&error.to_string()),
        }
    }

    fn end(
        &mut self,
        exit_code: Option<i32>,
        signal: Option<i32>,
        failure: Option<&str>,
        log: &[u8],
    ) {
        self.ended = true;
        if self.recorder.only_failures {
            if exit_code == Some(0) {
                return;
            }
            if let Some(start) = self.unreported.take() {
                self.recorder.send(ToolRunReport::Started(start));
            }
        }
        self.recorder.send(ToolRunReport::Ended(ToolRunEnd {
            run_id: self.run_id.clone(),
            duration_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            exit_code,
            signal,
            failure: failure.map(|reason| log_tail(reason.as_bytes())),
            log_tail: log_tail(log),
        }));
    }
}

impl Drop for ActiveToolRun {
    fn drop(&mut self) {
        if !self.ended {
            self.end(None, None, Some("the worker stopped the tool"), &[]);
        }
    }
}

fn log_tail(log: &[u8]) -> String {
    let start = log.len().saturating_sub(MAX_TOOL_RUN_LOG_BYTES);
    let mut tail = String::from_utf8_lossy(&log[start..]).into_owned();
    // A byte that is not UTF-8 grows to three when it is replaced.
    let excess = tail.len().saturating_sub(MAX_TOOL_RUN_LOG_BYTES);
    tail.drain(..tail.ceil_char_boundary(excess));
    tail
}

/// The reports of one operation, in the order they were made.
#[derive(Debug)]
pub struct ToolRunReports(UnboundedReceiver<ToolRunReport>);

impl ToolRunReports {
    /// The next report. Waits for ever once the operation has dropped its recorder, so it can
    /// stand beside the operation in a `select!`.
    pub async fn next(&mut self) -> ToolRunReport {
        match self.0.recv().await {
            Some(report) => report,
            None => std::future::pending().await,
        }
    }

    /// A report that is already waiting.
    pub fn try_next(&mut self) -> Option<ToolRunReport> {
        self.0.try_recv().ok()
    }
}

/// The frame that carries `report`.
#[must_use]
pub fn tool_run_frame(lease_id: LeaseId, seq: u64, report: ToolRunReport) -> ProgressFrame {
    ProgressFrame::ToolRun {
        lease_id,
        seq,
        emitted_at: OffsetDateTime::now_utc(),
        report,
    }
}

#[cfg(test)]
#[path = "tool_run_test.rs"]
mod tests;
