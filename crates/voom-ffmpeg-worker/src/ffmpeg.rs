mod args;
mod audio;
mod audio_args;
mod audio_probe;
mod audio_verify;
pub(crate) mod content;
mod copied_audio;
pub(crate) mod cover_art;
pub(crate) mod film;
mod frozen;
mod options;
mod probe;
mod process;
mod quality;
mod restated;
mod tag;
mod video;
mod webvtt;

#[cfg(test)]
mod ffmpeg_test_support;

pub use args::{container_args, cpu_filter_args, video_codec_args};
pub use audio::{run_ffmpeg_extract_audio, run_ffmpeg_transcode_audio};
pub(crate) use audio_args::{audio_encoder, pcm_precision};
pub use cover_art::CoverArt;
pub use probe::probe_input;
pub(crate) use quality::{
    BANDING_TEST_GRAPH, convert_to_target, quality_test_graphs, score_files, take_pictures,
};
pub use quality::{BuiltInScorer, available_scorers};
pub use restated::RestatedTrack;
pub use tag::SourceTags;
pub use video::run_ffmpeg_transcode;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use thiserror::Error;
use tokio::time::Duration;
use voom_core::QualityMetric;
use voom_worker_protocol::{
    AudioDispositionFact, AudioOutputStreamFact, NvidiaVideoAcceleratorDescriptor, ToolRunRecorder,
    VaapiVideoAcceleratorDescriptor, VideoToolboxVideoAcceleratorDescriptor,
};

/// The video encoders advertised by every ffmpeg build voom supports.
pub const ALL_VIDEO_ENCODERS: [&str; 7] = [
    "libx265",
    "libsvtav1",
    "libaom-av1",
    "hevc_nvenc",
    "hevc_vaapi",
    "h264_videotoolbox",
    "hevc_videotoolbox",
];

/// Audio encoders recognized by the worker; availability is checked per operation.
pub const ALL_AUDIO_ENCODERS: [&str; 8] = [
    "aac",
    "libopus",
    "eac3",
    "ac3",
    "flac",
    "alac",
    "pcm_s16le",
    "pcm_s24le",
];

const VAAPI_HEVC_ENCODER: &str = "hevc_vaapi";

/// The VAAPI device this worker bound itself to.
///
/// `render_node` is the node preflight resolved the configured PCI address to and
/// then ran its capability probes on, carried here so command generation names the
/// same device the probe proved. Re-resolving the address per command would
/// duplicate that lookup and could disagree with it; a hardcoded
/// `/dev/dri/renderD128` would be wrong on any host whose enumeration differs
/// (ADR 0052 §1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaapiDeviceBinding {
    pub render_node: PathBuf,
    pub descriptor: VaapiVideoAcceleratorDescriptor,
}

/// The one accelerator a worker is bound to, if any.
///
/// One worker binds one device, so this is a single enum rather than one `Option`
/// per backend: a config that could hold both would make "which device did this
/// worker bind" ambiguous exactly where the argv builder must not guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceleratorBinding {
    Nvidia(NvidiaVideoAcceleratorDescriptor),
    Vaapi(VaapiDeviceBinding),
    VideoToolbox(VideoToolboxVideoAcceleratorDescriptor),
}

/// What a running job does at the moment, for its progress messages.
#[derive(Debug, Clone, Default)]
pub(crate) struct Progress(Arc<Mutex<Option<String>>>);

impl Progress {
    pub(crate) fn set(&self, message: String) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(message);
    }

    pub(crate) fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// What a job does is not part of a worker's configuration.
impl PartialEq for Progress {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Progress {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegConfig {
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub provider_version: String,
    /// How long one tool run may take, see `FfmpegConfig::for_length`.
    pub process_timeout: Duration,
    /// How long a tool may do nothing before it is stopped (ADR 0179).
    pub(crate) frozen_after: Duration,
    accelerator: Option<AcceleratorBinding>,
    available_video_encoders: BTreeSet<String>,
    available_audio_encoders: BTreeSet<String>,
    pcm_wavex: bool,
    audio_duration: bool,
    deinterlace_filter: bool,
    missing_film_filters: Vec<&'static str>,
    pub(crate) ffprobe_version: Option<String>,
    pub(crate) tool_runs: ToolRunRecorder,
    pub(crate) progress: Progress,
    /// Processor threads that one job uses to calculate scores.
    scoring_threads: usize,
    quality_metrics: BTreeSet<QualityMetric>,
    scorers: Vec<BuiltInScorer>,
    checked_options: options::CheckedOptions,
}

impl FfmpegConfig {
    /// Builds a config that assumes the supported audio/video encoders are available.
    ///
    /// Callers wiring a real ffmpeg build (e.g. `main`) must narrow this with
    /// [`FfmpegConfig::with_available_video_encoders`] using the preflight
    /// capabilities, and narrow audio encoders with
    /// [`FfmpegConfig::with_available_audio_encoders`], so absent encoders fail loud.
    #[must_use]
    pub fn new(
        ffmpeg_path: PathBuf,
        ffprobe_path: PathBuf,
        provider_version: String,
        process_timeout: Duration,
    ) -> Self {
        Self {
            ffmpeg_path,
            ffprobe_path,
            provider_version,
            process_timeout,
            frozen_after: frozen::FROZEN_AFTER,
            accelerator: None,
            pcm_wavex: false,
            audio_duration: false,
            deinterlace_filter: false,
            missing_film_filters: film::FILTERS.to_vec(),
            ffprobe_version: None,
            tool_runs: ToolRunRecorder::default(),
            progress: Progress::default(),
            scoring_threads: 1,
            quality_metrics: QualityMetric::ALL.into(),
            scorers: Vec::new(),
            checked_options: options::CheckedOptions::default(),
            available_audio_encoders: ALL_AUDIO_ENCODERS
                .iter()
                .map(|item| (*item).to_owned())
                .collect(),
            available_video_encoders: ALL_VIDEO_ENCODERS
                .iter()
                .map(|encoder| (*encoder).to_owned())
                .collect(),
        }
    }

    /// The config for work on media of this length: a tool gets the time limit again for every five
    /// minutes. The limit only ends tools that hang without being noticed (ADR 0179), so it leaves
    /// room for an encode at one picture per second.
    #[must_use]
    pub(crate) fn for_length(&self, length_ms: Option<u64>) -> Self {
        /// A week with the usual limit, in case a file states a wrong length.
        const MOST: u64 = 84;
        let times = length_ms.unwrap_or(0).div_ceil(300_000).clamp(1, MOST);
        Self {
            process_timeout: self
                .process_timeout
                .saturating_mul(u32::try_from(times).unwrap_or(u32::MAX)),
            ..self.clone()
        }
    }

    /// Records the observed `ffprobe` version, for the reports of its runs.
    #[must_use]
    pub fn with_ffprobe_version(mut self, version: String) -> Self {
        self.ffprobe_version = Some(version);
        self
    }

    /// Restricts the config to the given set of available video encoders.
    #[must_use]
    pub fn with_available_video_encoders(
        mut self,
        encoders: impl IntoIterator<Item = String>,
    ) -> Self {
        self.available_video_encoders = encoders.into_iter().collect();
        self
    }

    /// Returns true when the named video encoder is available in this build.
    #[must_use]
    pub fn has_video_encoder(&self, encoder: &str) -> bool {
        self.available_video_encoders.contains(encoder)
    }

    /// Restricts audio encoding to the build's observed encoder set.
    #[must_use]
    pub fn with_available_audio_encoders(
        mut self,
        encoders: impl IntoIterator<Item = String>,
    ) -> Self {
        self.available_audio_encoders = encoders.into_iter().collect();
        self
    }

    /// Returns whether the build provides the requested audio encoder.
    #[must_use]
    pub fn has_audio_encoder(&self, encoder: &str) -> bool {
        self.available_audio_encoders.contains(encoder)
    }

    /// Records the observed Matroska PCM WAVEX mux capability.
    #[must_use]
    pub const fn with_pcm_wavex(mut self, available: bool) -> Self {
        self.pcm_wavex = available;
        self
    }

    /// Whether PCM can retain explicit channel layout in Matroska.
    #[must_use]
    pub const fn has_pcm_wavex(&self) -> bool {
        self.pcm_wavex
    }

    /// Records the observed duration-only Matroska capability.
    #[must_use]
    pub const fn with_audio_duration(mut self, available: bool) -> Self {
        self.audio_duration = available;
        self
    }

    /// Whether the muxer can preserve positive observed audio durations.
    #[must_use]
    pub const fn has_audio_duration(&self) -> bool {
        self.audio_duration
    }

    /// Records whether the build has the deinterlacing filter.
    #[must_use]
    pub const fn with_deinterlace_filter(mut self, available: bool) -> Self {
        self.deinterlace_filter = available;
        self
    }

    /// Whether this build can deinterlace.
    #[must_use]
    pub const fn has_deinterlace_filter(&self) -> bool {
        self.deinterlace_filter
    }

    /// Records which filters for the pictures of a film the build lacks.
    #[must_use]
    pub fn with_missing_film_filters(mut self, missing: Vec<&'static str>) -> Self {
        self.missing_film_filters = missing;
        self
    }

    /// The filters for the pictures of a film that this build lacks.
    #[must_use]
    pub fn missing_film_filters(&self) -> &[&'static str] {
        &self.missing_film_filters
    }

    /// Restricts the config to the quality metrics that this build proved.
    #[must_use]
    pub fn with_quality_metrics(
        mut self,
        metrics: impl IntoIterator<Item = QualityMetric>,
    ) -> Self {
        self.quality_metrics = metrics.into_iter().collect();
        self
    }

    /// Sets the scorers for finished files that this build proved.
    #[must_use]
    pub fn with_scorers(mut self, scorers: Vec<BuiltInScorer>) -> Self {
        self.scorers = scorers;
        self
    }

    #[must_use]
    pub fn has_quality_metric(&self, metric: QualityMetric) -> bool {
        self.quality_metrics.contains(&metric)
    }

    /// Sets how many processor threads one job uses to calculate scores.
    #[must_use]
    pub fn with_scoring_threads(mut self, threads: usize) -> Self {
        self.scoring_threads = threads.max(1);
        self
    }

    /// Binds this worker configuration to one accelerator descriptor.
    #[must_use]
    pub fn with_accelerator(mut self, accelerator: NvidiaVideoAcceleratorDescriptor) -> Self {
        self.accelerator = Some(AcceleratorBinding::Nvidia(accelerator));
        self
    }

    /// Binds this worker configuration to one VAAPI render node and its
    /// probe-proven capability.
    #[must_use]
    pub fn with_vaapi_device(mut self, binding: VaapiDeviceBinding) -> Self {
        self.accelerator = Some(AcceleratorBinding::Vaapi(binding));
        self
    }

    /// Binds the config to the `VideoToolbox` host this worker proved at startup.
    #[must_use]
    pub fn with_videotoolbox_device(
        mut self,
        descriptor: VideoToolboxVideoAcceleratorDescriptor,
    ) -> Self {
        self.accelerator = Some(AcceleratorBinding::VideoToolbox(descriptor));
        self
    }

    /// The accelerator this worker bound, if any. `None` means a software worker.
    #[must_use]
    pub const fn accelerator(&self) -> Option<&AcceleratorBinding> {
        self.accelerator.as_ref()
    }

    /// The bound NVIDIA device, or `None` on any other worker.
    #[must_use]
    pub const fn nvidia(&self) -> Option<&NvidiaVideoAcceleratorDescriptor> {
        match &self.accelerator {
            Some(AcceleratorBinding::Nvidia(descriptor)) => Some(descriptor),
            Some(AcceleratorBinding::Vaapi(_) | AcceleratorBinding::VideoToolbox(_)) | None => None,
        }
    }

    /// The bound VAAPI device, or `None` on any other worker.
    #[must_use]
    pub const fn vaapi(&self) -> Option<&VaapiDeviceBinding> {
        match &self.accelerator {
            Some(AcceleratorBinding::Vaapi(binding)) => Some(binding),
            Some(AcceleratorBinding::Nvidia(_) | AcceleratorBinding::VideoToolbox(_)) | None => {
                None
            }
        }
    }

    /// The bound `VideoToolbox` host, or `None` on any other worker.
    #[must_use]
    pub const fn videotoolbox(&self) -> Option<&VideoToolboxVideoAcceleratorDescriptor> {
        match &self.accelerator {
            Some(AcceleratorBinding::VideoToolbox(descriptor)) => Some(descriptor),
            Some(AcceleratorBinding::Nvidia(_) | AcceleratorBinding::Vaapi(_)) | None => None,
        }
    }
}

#[derive(Debug, Error)]
pub enum FfmpegError {
    #[error("ffmpeg failed: {0}")]
    FfmpegFailed(String),
    #[error("ffprobe failed: {0}")]
    FfprobeFailed(String),
    /// The system ended the tool by a signal, so it neither finished nor refused anything.
    #[error("{0}")]
    Crashed(String),
    #[error("malformed media: {0}")]
    MalformedMedia(String),
    #[error("output facts mismatch: {0}")]
    OutputFactsMismatch(String),
    #[error("unsupported input: {0}")]
    UnsupportedInput(String),
    /// Refused before ffmpeg ran: this worker cannot do what the request asks,
    /// or cannot do it for this source. A source that contradicts what the
    /// request recorded about it is an `OutputFactsMismatch`.
    #[error("request rejected: {0}")]
    RequestRejected(String),
}

/// Facts probed from the output file after a successful transcode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputProbe {
    pub container: String,
    pub video_codec: String,
    pub width: u32,
    pub height: u32,
    pub pixel_format: String,
}

/// Facts probed from the input file before transcoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputProbe {
    pub video_stream_index: u64,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub pixel_format: String,
    pub codec_profile: Option<String>,
    pub codec_level: Option<String>,
    pub video_stream_count: u32,
    pub cover_art: Vec<CoverArt>,
    pub attachment_count: usize,
    pub forced_subtitle_ordinals: Vec<usize>,
    pub has_unnamed_subtitles: bool,
    pub restated_tracks: Vec<RestatedTrack>,
    pub statistics_tags: Vec<String>,
    /// Colour properties the video stream does not state, by their `setparams` option name.
    pub unstated_colour: Vec<&'static str>,
    /// `setfield` mode of an interlaced source whose codec does not mark its frames.
    pub unmarked_field_order: Option<&'static str>,
    /// Average frames per second as a fraction, when the file states it.
    pub frame_rate: Option<(u64, u64)>,
    /// The rate that `FFmpeg` gives to the encoder. It differs when the frame rate changes.
    pub encoder_frame_rate: Option<(u64, u64)>,
    /// Unit of the video's frame times in seconds, as a fraction.
    pub time_base: Option<(u64, u64)>,
    pub is_hdr: bool,
    pub duration_ms: Option<u64>,
    pub tags: SourceTags,
}

/// Input facts needed to build a device-correct transcode command.
#[derive(Debug, Clone, Copy)]
pub struct VideoTranscodeInput<'a> {
    pub width: u32,
    pub height: u32,
    pub codec: &'a str,
    pub pixel_format: &'a str,
    pub forced_subtitle_ordinals: &'a [usize],
    pub has_unnamed_subtitles: bool,
    pub restated_tracks: &'a [RestatedTrack],
    pub cover_art: &'a [CoverArt],
    pub attachment_count: usize,
    pub statistics_tags: &'a [String],
    pub unstated_colour: &'a [&'static str],
    pub unmarked_field_order: Option<&'static str>,
    /// Average frames per second as a fraction, when the file states it.
    pub frame_rate: Option<(u64, u64)>,
    /// The rate that `FFmpeg` gives to the encoder. It differs when the frame rate changes.
    pub encoder_frame_rate: Option<(u64, u64)>,
    /// Unit of the video's frame times in seconds, as a fraction.
    pub time_base: Option<(u64, u64)>,
    pub tags: &'a SourceTags,
}

impl<'a> From<&'a InputProbe> for VideoTranscodeInput<'a> {
    fn from(probe: &'a InputProbe) -> Self {
        Self {
            width: probe.width,
            height: probe.height,
            codec: &probe.codec,
            pixel_format: &probe.pixel_format,
            forced_subtitle_ordinals: &probe.forced_subtitle_ordinals,
            has_unnamed_subtitles: probe.has_unnamed_subtitles,
            restated_tracks: &probe.restated_tracks,
            cover_art: &probe.cover_art,
            attachment_count: probe.attachment_count,
            statistics_tags: &probe.statistics_tags,
            unstated_colour: &probe.unstated_colour,
            unmarked_field_order: probe.unmarked_field_order,
            frame_rate: probe.frame_rate,
            encoder_frame_rate: probe.encoder_frame_rate,
            time_base: probe.time_base,
            tags: &probe.tags,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOutputProbe {
    pub container: String,
    pub audio_codecs: Vec<String>,
    pub selected_output_streams: Vec<AudioOutputStreamFact>,
    pub output_language: Option<String>,
    pub output_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceAudioFact {
    pub sample_rate: Option<u32>,
    pub sample_format: Option<String>,
    pub bits_per_sample: Option<u8>,
    pub snapshot_stream_id: Option<String>,
    pub provider_stream_index: u32,
    pub audio_ordinal: usize,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: Option<bool>,
    pub disposition: Option<AudioDispositionFact>,
    pub channels: Option<u64>,
    pub channel_layout: Option<String>,
    pub statistics_tags: Vec<String>,
}

pub const DEFAULT_PROCESS_TIMEOUT: Duration = Duration::from_hours(2);

#[cfg(test)]
#[path = "ffmpeg_test.rs"]
mod tests;
