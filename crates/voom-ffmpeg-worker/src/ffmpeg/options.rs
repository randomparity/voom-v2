//! Proof that the encoder uses the options of a profile (ADR 0171).
//!
//! `FFmpeg` and the encoders accept an option that they do not know, or cannot use with the other
//! settings, with no more than a line in their log.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::process::Command;
use voom_core::EncoderOptions;
use voom_worker_protocol::{MediaTool, ToolRunPurpose, TranscodeVideoProfile};

use super::process::{command_error, diagnostic, recorded_output, run_ffmpeg_command};
use super::{FfmpegConfig, FfmpegError};

/// The arguments of the test encodes that passed since this worker started.
#[derive(Debug, Clone, Default)]
pub(super) struct CheckedOptions(Arc<Mutex<BTreeSet<Vec<OsString>>>>);

/// What a worker already tried is not part of its configuration.
impl PartialEq for CheckedOptions {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for CheckedOptions {}

impl CheckedOptions {
    fn passed(&self, args: &[OsString]) -> bool {
        let checked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        checked.contains(args)
    }

    fn insert(&self, args: Vec<OsString>) {
        let mut checked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        checked.insert(args);
    }
}

/// Runs the test encode, unless the same one already passed.
///
/// # Errors
/// Returns `FfmpegError::RequestRejected` with the words of the encoder when it refuses or ignores
/// an option, and `FfmpegError::FfmpegFailed` when the test encode fails for another reason.
pub(super) async fn check(
    config: &FfmpegConfig,
    mut command: Command,
    profile: &TranscodeVideoProfile,
) -> Result<(), FfmpegError> {
    let args: Vec<OsString> = command.as_std().get_args().map(OsString::from).collect();
    if config.checked_options.passed(&args) {
        return Ok(());
    }
    let output = recorded_output(
        config,
        &mut command,
        ToolRunPurpose::SettingsCheck,
        MediaTool::Ffmpeg,
        FfmpegError::FfmpegFailed,
    )
    .await?;
    refuse_ignored(profile, &output.stderr)?;
    // An encoder that crashes, for example without memory, refused nothing.
    if output.status.code().is_none() {
        return Err(FfmpegError::Crashed(format!(
            "{} in the test encode with encoder_options: {}",
            MediaTool::Ffmpeg.exit_text(output.status),
            diagnostic(&output)
        )));
    }
    if !output.status.success() {
        let message = format!(
            "the test encode with encoder_options failed: {}",
            command_error(MediaTool::Ffmpeg, &output)
        );
        // Anything else may be a passing fault of this machine, such as a busy GPU.
        return Err(if refused(&output.stderr) {
            FfmpegError::RequestRejected(message)
        } else {
            FfmpegError::FfmpegFailed(message)
        });
    }
    config.checked_options.insert(args);
    Ok(())
}

/// Runs an encode with the settings of a job.
///
/// # Errors
/// Fails like any `FFmpeg` run, and also when the encoder ignored an option.
pub(super) async fn encode(
    config: &FfmpegConfig,
    command: Command,
    profile: &TranscodeVideoProfile,
    purpose: ToolRunPurpose,
) -> Result<(), FfmpegError> {
    let output = run_ffmpeg_command(config, command, purpose).await?;
    refuse_ignored(profile, &output.stderr)
}

/// # Errors
/// Returns `FfmpegError::RequestRejected` when the log of an encode says that an option of the
/// profile was not used.
fn refuse_ignored(profile: &TranscodeVideoProfile, log: &[u8]) -> Result<(), FfmpegError> {
    let log = String::from_utf8_lossy(log);
    match lines(&log).find(|line| is_ignored(profile, line)) {
        Some(line) => Err(FfmpegError::RequestRejected(format!(
            "`{}` did not use the settings as given: {line}",
            profile.encoder
        ))),
        None => Ok(()),
    }
}

/// `FFmpeg` ends its progress lines with a carriage return.
fn lines(log: &str) -> impl Iterator<Item = &str> {
    log.split(['\n', '\r'])
}

/// Whether the encoder names a parameter that it does not take. `FFmpeg` itself reports `Invalid
/// argument` for every encoder that does not start, also when the GPU is gone.
fn refused(log: &[u8]) -> bool {
    let log = String::from_utf8_lossy(log);
    lines(&log).any(|line| {
        (line.starts_with("x265 [error]") && !line.contains("alloc"))
            || line.contains("Error setting encoder parameters: bad parameter")
            || line.contains("Error setting option")
            || line.contains(": Invalid parameter")
            || line.contains("InitializeEncoder failed: invalid param")
    })
}

/// Words with which the encoders say that they changed or dropped a setting.
const CHANGED: [&str; 11] = [
    "clipping",
    "disab",
    "forc",
    "ignored",
    "lowering",
    "not support",
    "requires",
    "resetting",
    "set to",
    "setting ",
    "unsupported",
];

/// Known messages with a word from [`CHANGED`], and the options they are about. A message is
/// harmless when the profile sets none of these: it is then about the encoder's own choice.
const KNOWN: &[(&str, &[&str])] = &[
    ("lookahead-slices", &[]),
    ("lookahead threads", &[]),
    ("--wpp", &[]),
    ("decoder level with constant rate", &[]),
    ("limit-tu disabled", &[]),
    ("lowering vbv", &[]),
    ("vbv maxrate", &[]),
    ("vbv bufsize", &[]),
    ("b pyramid", &[]),
    ("lowering max references", &["ref"]),
    ("disabling adaptive b-frames", &["b-adapt"]),
    ("cutree", &["cutree"]),
    ("--tskip", &["tskip"]),
    ("--rect", &["rect"]),
    ("qgsize", &[]),
    ("for 444 input", &["cbqpoffs", "crqpoffs"]),
    ("setting preset to", &[]),
    ("look_ahead_distance", &[]),
    ("tpl is disabled", &[]),
    ("setting aq mode to 0", &[]),
    ("restoration filtering", &[]),
    ("screen-content detection", &["scm"]),
    ("quantization matrices", &["enable-qm", "qm-min", "qm-max"]),
    ("film grain denoise apply signal", &["film-grain-denoise"]),
    (
        "variance boost",
        &[
            "enable-variance-boost",
            "variance-boost-strength",
            "variance-octile",
        ],
    ),
];

fn is_ignored(profile: &TranscodeVideoProfile, line: &str) -> bool {
    if line.starts_with(&format!("[{} @ ", profile.encoder)) {
        return [
            "Unknown option",
            "Invalid value for",
            "Error parsing option",
        ]
        .iter()
        .any(|words| line.contains(words));
    }
    let warning = line
        .strip_prefix("x265 [warning]")
        .or_else(|| line.strip_prefix("Svt[warn]"));
    let Some(warning) = warning.map(str::to_ascii_lowercase) else {
        return false;
    };
    if profile.encoder_options.is_empty() || !CHANGED.iter().any(|word| warning.contains(word)) {
        return false;
    }
    match KNOWN.iter().find(|(words, _)| warning.contains(words)) {
        Some((_, options)) => sets_any(&profile.encoder_options, options),
        None => true,
    }
}

fn sets_any(options: &EncoderOptions, names: &[&str]) -> bool {
    names.iter().any(|name| options.get(name).is_some())
}

#[cfg(test)]
#[path = "options_test.rs"]
mod tests;
