use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

mod nvidia;
mod process;
mod vaapi;
mod videotoolbox;

pub use nvidia::{NvidiaPreflight, NvidiaPreflightConfig, preflight_with_nvidia};
pub use vaapi::{
    DRI_ROOT_ENV, DRM_SYSFS_ROOT_ENV, VAAPI_DEVICE_ENV, VAAPI_MAX_SESSIONS_ENV, VaapiPreflight,
    VaapiPreflightConfig, VaapiProbeClocks, preflight_with_vaapi,
};
pub use videotoolbox::{
    VideoToolboxPreflight, VideoToolboxPreflightConfig, preflight_with_videotoolbox,
};

use voom_core::QualityMetric;
use voom_worker_protocol::MediaTool;
use voom_worker_protocol::startup::{FFMPEG_PROFILE_ENV, FFPROBE_PROFILE_ENV, MediaToolProfile};

use nvidia::validate_nvidia_uuid;
use vaapi::{VAAPI_HEVC_ENCODER, vaapi_config_from_env_values};

use crate::ffmpeg::{
    BANDING_TEST_GRAPH, BuiltInScorer, available_scorers, film, quality_test_graphs,
};

use process::{
    PROBE_TIMEOUT, command_text, first_output_line, note_ffmpeg_version, parse_token,
    require_executable_file, resolve_binary, tool_output_within,
};

const NVIDIA_DEVICE_ENV: &str = "VOOM_NVIDIA_DEVICE";
const NVIDIA_MAX_SESSIONS_ENV: &str = "VOOM_NVIDIA_MAX_SESSIONS";
const NVIDIA_SMI_BIN_ENV: &str = "VOOM_NVIDIA_SMI_BIN";
const DEFAULT_NVIDIA_SMI_BIN: &str = "nvidia-smi";
const VIDEOTOOLBOX_RESOURCE_ID_ENV: &str = "VOOM_VIDEOTOOLBOX_RESOURCE_ID";
const VIDEOTOOLBOX_MAX_SESSIONS_ENV: &str = "VOOM_VIDEOTOOLBOX_MAX_SESSIONS";

/// Shared `FFmpeg` capabilities plus any accelerator-specific startup proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegPreflight {
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub ffmpeg_version: String,
    pub ffprobe_version: String,
    pub hevc_encoder: String,
    pub svtav1_encoder: String,
    pub libaom_encoder: String,
    pub aac_encoder: String,
    pub opus_encoder: String,
    pub ac3_encoder: String,
    pub eac3_encoder: String,
    pub flac_encoder: String,
    pub alac_encoder: String,
    pub pcm_s16le_encoder: String,
    pub pcm_s24le_encoder: String,
    pub pcm_wavex: bool,
    pub audio_duration: bool,
    pub deinterlace_filter: bool,
    pub missing_film_filters: Vec<&'static str>,
    /// The metrics with which this build scored a test picture.
    pub quality_metrics: Vec<QualityMetric>,
    /// The scorers for finished files with which this build scored a test picture.
    pub scorers: Vec<BuiltInScorer>,
    pub matroska_muxer: String,
    pub mp4_muxer: String,
    pub ogg_muxer: String,
    pub nvidia: Option<NvidiaPreflight>,
    pub vaapi: Option<VaapiPreflight>,
    pub videotoolbox: Option<VideoToolboxPreflight>,
}

impl FfmpegPreflight {
    /// Returns true when the named encoder was detected during preflight.
    #[must_use]
    pub fn has_encoder(&self, encoder: &str) -> bool {
        match encoder {
            "libx265" => !self.hevc_encoder.is_empty(),
            "libsvtav1" => !self.svtav1_encoder.is_empty(),
            "libaom-av1" => !self.libaom_encoder.is_empty(),
            "aac" => !self.aac_encoder.is_empty(),
            "libopus" => !self.opus_encoder.is_empty(),
            "ac3" => !self.ac3_encoder.is_empty(),
            "eac3" => !self.eac3_encoder.is_empty(),
            "flac" => !self.flac_encoder.is_empty(),
            "alac" => !self.alac_encoder.is_empty(),
            "pcm_s16le" => !self.pcm_s16le_encoder.is_empty(),
            "pcm_s24le" => !self.pcm_s24le_encoder.is_empty(),
            _ => self.has_hardware_encoder(encoder),
        }
    }

    fn has_hardware_encoder(&self, encoder: &str) -> bool {
        match encoder {
            "hevc_nvenc" => self.nvidia.is_some(),
            VAAPI_HEVC_ENCODER => self.vaapi.as_ref().is_some_and(|vaapi| {
                vaapi
                    .encoders
                    .iter()
                    .any(|proven| proven == VAAPI_HEVC_ENCODER)
            }),
            "h264_videotoolbox" | "hevc_videotoolbox" => self
                .videotoolbox
                .as_ref()
                .is_some_and(|preflight| preflight.encoders.iter().any(|item| item == encoder)),
            _ => false,
        }
    }

    /// Returns true when the named muxer was detected during preflight.
    #[must_use]
    pub fn has_muxer(&self, muxer: &str) -> bool {
        match muxer {
            "matroska" | "mkv" => !self.matroska_muxer.is_empty(),
            "mp4" => !self.mp4_muxer.is_empty(),
            "ogg" => !self.ogg_muxer.is_empty(),
            _ => false,
        }
    }
}

/// Failure to prove the `FFmpeg` binaries or configured accelerator at startup.
#[derive(Debug, thiserror::Error)]
pub enum FfmpegPreflightError {
    #[error("ffmpeg preflight failed: {0}")]
    Failed(String),
}

pub const FFMPEG_BIN_ENV: &str = "VOOM_FFMPEG_BIN";
pub const FFPROBE_BIN_ENV: &str = "VOOM_FFPROBE_BIN";
const DEFAULT_FFMPEG_BIN: &str = "ffmpeg";
const DEFAULT_FFPROBE_BIN: &str = "ffprobe";

/// Resolves process configuration and runs the selected preflight path.
///
/// # Errors
///
/// Returns an error when environment configuration conflicts or any required capability cannot be
/// proven.
pub fn preflight_from_process_env() -> Result<FfmpegPreflight, FfmpegPreflightError> {
    let ffmpeg =
        std::env::var_os(FFMPEG_BIN_ENV).unwrap_or_else(|| OsString::from(DEFAULT_FFMPEG_BIN));
    let ffprobe =
        std::env::var_os(FFPROBE_BIN_ENV).unwrap_or_else(|| OsString::from(DEFAULT_FFPROBE_BIN));
    let ffmpeg_path = resolve_binary(&ffmpeg);
    let ffprobe_path = resolve_binary(&ffprobe);
    let nvidia = nvidia_config_from_process_env()?;
    let vaapi = vaapi_config_from_process_env()?;
    let videotoolbox = videotoolbox_config_from_process_env()?;
    let ffmpeg_profile = MediaToolProfile::from_env(FFMPEG_PROFILE_ENV)
        .map_err(|error| FfmpegPreflightError::Failed(error.to_string()))?;
    let ffprobe_profile = MediaToolProfile::from_env(FFPROBE_PROFILE_ENV)
        .map_err(|error| FfmpegPreflightError::Failed(error.to_string()))?;
    if (ffmpeg_profile == MediaToolProfile::Container
        || ffprobe_profile == MediaToolProfile::Container)
        && (nvidia.is_some() || vaapi.is_some() || videotoolbox.is_some())
    {
        return Err(FfmpegPreflightError::Failed(
            "container media profiles exceed the preserved native accelerator startup budgets"
                .to_owned(),
        ));
    }
    // One worker binds one accelerator (ADR 0049 §5), so a second configured backend
    // is a supervisor error rather than a preference to resolve here. The tuple match
    // means a fourth backend cannot be added without deciding this rule again.
    match (nvidia, vaapi, videotoolbox) {
        (Some(config), None, None) => preflight_with_nvidia(&ffmpeg_path, &ffprobe_path, &config),
        (None, Some(config), None) => preflight_with_vaapi(&ffmpeg_path, &ffprobe_path, &config),
        (None, None, Some(config)) => {
            preflight_with_videotoolbox(&ffmpeg_path, &ffprobe_path, &config)
        }
        (None, None, None) => preflight_with_selected_paths(
            &ffmpeg_path,
            &ffprobe_path,
            ffmpeg_profile,
            ffprobe_profile,
        ),
        _ => Err(FfmpegPreflightError::Failed(
            "NVIDIA, VAAPI, and VideoToolbox configurations are mutually exclusive; one worker \
             binds one accelerator, so run one worker per device"
                .to_owned(),
        )),
    }
}

fn nvidia_config_from_process_env() -> Result<Option<NvidiaPreflightConfig>, FfmpegPreflightError> {
    let device = std::env::var(NVIDIA_DEVICE_ENV).ok();
    let sessions = std::env::var(NVIDIA_MAX_SESSIONS_ENV).ok();
    let Some(device_uuid) = device else {
        if sessions.is_some() {
            return Err(FfmpegPreflightError::Failed(format!(
                "{NVIDIA_MAX_SESSIONS_ENV} requires {NVIDIA_DEVICE_ENV}"
            )));
        }
        return Ok(None);
    };
    validate_nvidia_uuid(&device_uuid)?;
    let max_sessions = sessions
        .as_deref()
        .unwrap_or("1")
        .parse::<u32>()
        .map_err(|error| {
            FfmpegPreflightError::Failed(format!(
                "{NVIDIA_MAX_SESSIONS_ENV} must be an integer in 1..=16: {error}"
            ))
        })?;
    if !(1..=16).contains(&max_sessions) {
        return Err(FfmpegPreflightError::Failed(format!(
            "{NVIDIA_MAX_SESSIONS_ENV} must be in 1..=16"
        )));
    }
    let nvidia_smi = std::env::var_os(NVIDIA_SMI_BIN_ENV)
        .unwrap_or_else(|| OsString::from(DEFAULT_NVIDIA_SMI_BIN));
    Ok(Some(NvidiaPreflightConfig {
        device_uuid,
        max_sessions,
        nvidia_smi_path: resolve_binary(&nvidia_smi),
    }))
}

fn videotoolbox_config_from_process_env()
-> Result<Option<VideoToolboxPreflightConfig>, FfmpegPreflightError> {
    let resource_id = std::env::var(VIDEOTOOLBOX_RESOURCE_ID_ENV).ok();
    let sessions = std::env::var(VIDEOTOOLBOX_MAX_SESSIONS_ENV).ok();
    let Some(resource_id) = resource_id else {
        if sessions.is_some() {
            return Err(FfmpegPreflightError::Failed(format!(
                "{VIDEOTOOLBOX_MAX_SESSIONS_ENV} requires {VIDEOTOOLBOX_RESOURCE_ID_ENV}"
            )));
        }
        return Ok(None);
    };
    validate_resource_id(&resource_id)?;
    let max_sessions = sessions
        .as_deref()
        .unwrap_or("1")
        .parse::<u32>()
        .map_err(|error| {
            FfmpegPreflightError::Failed(format!(
                "{VIDEOTOOLBOX_MAX_SESSIONS_ENV} must be an integer in 1..=16: {error}"
            ))
        })?;
    if !(1..=16).contains(&max_sessions) {
        return Err(FfmpegPreflightError::Failed(format!(
            "{VIDEOTOOLBOX_MAX_SESSIONS_ENV} must be in 1..=16"
        )));
    }
    Ok(Some(VideoToolboxPreflightConfig {
        resource_id,
        max_sessions,
    }))
}

fn validate_resource_id(resource_id: &str) -> Result<(), FfmpegPreflightError> {
    if resource_id.len() == 64
        && resource_id
            .chars()
            .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase())
    {
        return Ok(());
    }
    Err(FfmpegPreflightError::Failed(
        "VideoToolbox resource ID must be a lowercase SHA-256 digest".to_owned(),
    ))
}

/// Proves the required shared `FFmpeg` and `FFprobe` versions, encoders, and muxers.
///
/// # Errors
///
/// Returns an error when either binary is unavailable or a required shared capability is absent.
pub fn preflight_with_paths(
    ffmpeg_path: &Path,
    ffprobe_path: &Path,
) -> Result<FfmpegPreflight, FfmpegPreflightError> {
    preflight_with_selected_paths(
        ffmpeg_path,
        ffprobe_path,
        MediaToolProfile::Native,
        MediaToolProfile::Native,
    )
}

fn preflight_with_selected_paths(
    ffmpeg_path: &Path,
    ffprobe_path: &Path,
    ffmpeg_profile: MediaToolProfile,
    ffprobe_profile: MediaToolProfile,
) -> Result<FfmpegPreflight, FfmpegPreflightError> {
    preflight_with_timeouts(
        ffmpeg_path,
        ffprobe_path,
        ffmpeg_profile,
        ffmpeg_profile.command_timeout(PROBE_TIMEOUT),
        ffprobe_profile.command_timeout(PROBE_TIMEOUT),
    )
}

fn preflight_with_timeouts(
    ffmpeg_path: &Path,
    ffprobe_path: &Path,
    ffmpeg_profile: MediaToolProfile,
    ffmpeg_timeout: Duration,
    ffprobe_timeout: Duration,
) -> Result<FfmpegPreflight, FfmpegPreflightError> {
    require_executable_file("ffmpeg", ffmpeg_path)?;
    require_executable_file("ffprobe", ffprobe_path)?;

    let ffmpeg = |args: &[&str]| -> io::Result<Output> {
        let mut command = Command::new(ffmpeg_path);
        command.arg("-hide_banner").args(args);
        tool_output_within(MediaTool::Ffmpeg, &mut command, ffmpeg_timeout)
    };
    let ffmpeg_version = first_output_line("ffmpeg -hide_banner -version", ffmpeg(&["-version"]))?;
    note_ffmpeg_version(&ffmpeg_version);
    let ffprobe_version = first_output_line(
        "ffprobe -hide_banner -version",
        tool_output_within(
            MediaTool::Ffprobe,
            Command::new(ffprobe_path).args(["-hide_banner", "-version"]),
            ffprobe_timeout,
        ),
    )?;
    let encoders = command_text("ffmpeg -hide_banner -encoders", ffmpeg(&["-encoders"]))?;
    let hevc_encoder = parse_token(&encoders, "libx265").ok_or_else(|| {
        FfmpegPreflightError::Failed(
            "ffmpeg does not advertise required libx265 encoder".to_owned(),
        )
    })?;
    let svtav1_encoder = parse_token(&encoders, "libsvtav1").ok_or_else(|| {
        FfmpegPreflightError::Failed(
            "ffmpeg does not advertise required libsvtav1 encoder".to_owned(),
        )
    })?;
    let libaom_encoder = parse_token(&encoders, "libaom-av1").unwrap_or_default();
    let aac_encoder = parse_token(&encoders, "aac").unwrap_or_default();
    let opus_encoder = parse_token(&encoders, "libopus").unwrap_or_default();
    let ac3_encoder = parse_token(&encoders, "ac3").unwrap_or_default();
    let eac3_encoder = parse_token(&encoders, "eac3").unwrap_or_default();
    let flac_encoder = parse_token(&encoders, "flac").unwrap_or_default();
    let alac_encoder = parse_token(&encoders, "alac").unwrap_or_default();
    let pcm_s16le_encoder = parse_token(&encoders, "pcm_s16le").unwrap_or_default();
    let pcm_s24le_encoder = parse_token(&encoders, "pcm_s24le").unwrap_or_default();
    let matroska_help = optional_text(
        "ffmpeg -hide_banner -h muxer=matroska",
        ffmpeg(&["-h", "muxer=matroska"]),
        ffmpeg_profile,
    )?;
    let pcm_wavex = matroska_help
        .as_ref()
        .is_some_and(|help| has_pcm_wavex_option(help));
    let audio_duration = matroska_help
        .as_ref()
        .is_some_and(|help| has_audio_duration_option(help));
    let filters = optional_text(
        "ffmpeg -hide_banner -filters",
        ffmpeg(&["-filters"]),
        ffmpeg_profile,
    )?;
    let deinterlace_filter = has_deinterlace_filter(filters.as_deref());
    let missing_film_filters = missing_film_filters(filters.as_deref());
    let (quality_metrics, scorers) = proven_quality(filters.as_deref(), &ffmpeg);
    let muxers = command_text("ffmpeg -hide_banner -muxers", ffmpeg(&["-muxers"]))?;
    let matroska_muxer = parse_token(&muxers, "matroska").ok_or_else(|| {
        FfmpegPreflightError::Failed("ffmpeg does not advertise required matroska muxer".to_owned())
    })?;
    let mp4_muxer = parse_token(&muxers, "mp4").ok_or_else(|| {
        FfmpegPreflightError::Failed("ffmpeg does not advertise required mp4 muxer".to_owned())
    })?;
    let ogg_muxer = parse_token(&muxers, "ogg").ok_or_else(|| {
        FfmpegPreflightError::Failed("ffmpeg does not advertise required ogg muxer".to_owned())
    })?;

    Ok(FfmpegPreflight {
        ffmpeg_path: ffmpeg_path.to_owned(),
        ffprobe_path: ffprobe_path.to_owned(),
        ffmpeg_version,
        ffprobe_version,
        hevc_encoder,
        svtav1_encoder,
        libaom_encoder,
        aac_encoder,
        opus_encoder,
        ac3_encoder,
        eac3_encoder,
        flac_encoder,
        alac_encoder,
        pcm_s16le_encoder,
        pcm_s24le_encoder,
        pcm_wavex,
        audio_duration,
        deinterlace_filter,
        missing_film_filters,
        quality_metrics,
        scorers,
        matroska_muxer,
        mp4_muxer,
        ogg_muxer,
        nvidia: None,
        vaapi: None,
        videotoolbox: None,
    })
}

#[expect(
    clippy::print_stderr,
    reason = "native optional failures retain their observable fallback"
)]
fn optional_text(
    command: &str,
    output: std::io::Result<std::process::Output>,
    profile: MediaToolProfile,
) -> Result<Option<String>, FfmpegPreflightError> {
    let required = profile == MediaToolProfile::Container
        || output
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::TimedOut);
    match command_text(command, output) {
        Ok(text) => Ok(Some(text)),
        Err(error) if required => Err(error),
        Err(error) => {
            eprintln!("optional capability probe failed: {error}");
            Ok(None)
        }
    }
}

#[expect(
    clippy::print_stderr,
    reason = "a worker reports at startup what its FFmpeg cannot do"
)]
fn has_deinterlace_filter(filters: Option<&str>) -> bool {
    let found = filters.is_some_and(|text| parse_token(text, "bwdif").is_some());
    if !found {
        eprintln!(
            "ffmpeg does not list the bwdif filter; this worker refuses jobs that deinterlace"
        );
    }
    found
}

#[expect(
    clippy::print_stderr,
    reason = "a worker reports at startup what its FFmpeg cannot do"
)]
fn missing_film_filters(filters: Option<&str>) -> Vec<&'static str> {
    let found = |name| filters.is_some_and(|text| parse_token(text, name).is_some());
    let missing: Vec<_> = film::FILTERS
        .into_iter()
        .filter(|name| !found(name))
        .collect();
    if !missing.is_empty() {
        eprintln!(
            "ffmpeg does not list these filters: {}; this worker refuses jobs that rebuild film",
            missing.join(", ")
        );
    }
    missing
}

/// Scores a short test picture with each metric and scorer, at the same time, because the worker
/// must become ready within a fixed time.
#[expect(
    clippy::print_stderr,
    reason = "a worker reports at startup what its FFmpeg cannot do"
)]
fn proven_quality(
    filters: Option<&str>,
    ffmpeg: &(impl Fn(&[&str]) -> io::Result<Output> + Sync),
) -> (Vec<QualityMetric>, Vec<BuiltInScorer>) {
    // The banding filter refuses smaller pictures.
    const PICTURE: &str = "testsrc2=size=320x180:rate=25";
    let test = |graph: &str| {
        let output = ffmpeg(&[
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            PICTURE,
            "-f",
            "lavfi",
            "-i",
            PICTURE,
            "-filter_complex",
            graph,
            "-frames:v",
            "3",
            "-f",
            "null",
            "-",
        ]);
        command_text("the test of a quality metric", output)
    };
    let is_listed = |filter| filters.is_some_and(|text| parse_token(text, filter).is_some());
    std::thread::scope(|scope| {
        let banding = is_listed("libvmaf").then(|| scope.spawn(|| test(BANDING_TEST_GRAPH)));
        let tests: Vec<_> = QualityMetric::ALL
            .into_iter()
            .map(|metric| {
                let (filter, graphs) = quality_test_graphs(metric);
                let listed = is_listed(filter);
                let runs = graphs.iter().filter(|_| listed);
                let runs: Vec<_> = runs.map(|graph| scope.spawn(|| test(graph))).collect();
                (metric, filter, runs)
            })
            .collect();
        let mut proven = Vec::new();
        for (metric, filter, runs) in tests {
            let listed = !runs.is_empty();
            let failure = runs.into_iter().find_map(|run| match run.join() {
                Ok(result) => result.err().map(|error| error.to_string()),
                Err(_) => Some("the test stopped".to_owned()),
            });
            match failure {
                None if listed => proven.push(metric),
                None => eprintln!(
                    "ffmpeg does not list the {filter} filter; this worker refuses jobs that \
                     measure quality with it"
                ),
                Some(error) => eprintln!(
                    "this worker refuses jobs that measure quality with {filter}: {error}"
                ),
            }
        }
        let banding = banding.is_some_and(|run| match run.join() {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => {
                eprintln!("this worker does not score banding: {error}");
                false
            }
            Err(_) => false,
        });
        let scorers = available_scorers(&proven, banding);
        (proven, scorers)
    })
}

fn vaapi_config_from_process_env() -> Result<Option<VaapiPreflightConfig>, FfmpegPreflightError> {
    let sessions = std::env::var(VAAPI_MAX_SESSIONS_ENV).ok();
    vaapi_config_from_env_values(
        std::env::var(VAAPI_DEVICE_ENV).ok(),
        sessions.as_deref(),
        std::env::var_os(DRI_ROOT_ENV),
        std::env::var_os(DRM_SYSFS_ROOT_ENV),
    )
}

#[cfg(test)]
#[path = "preflight_test.rs"]
mod tests;

fn has_pcm_wavex_option(help: &str) -> bool {
    help.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next() == Some("-pcm_wavex") && fields.next() == Some("<boolean>")
    })
}

fn has_audio_duration_option(help: &str) -> bool {
    help.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next() == Some("-preserve_audio_duration") && fields.next() == Some("<boolean>")
    })
}
