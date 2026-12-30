use clap::{Subcommand, ValueEnum};

#[derive(Subcommand, Debug, Clone)]
pub enum ProfileCommand {
    /// List the active video encode profiles.
    List,
    /// Show one video encode profile by name.
    Show {
        #[arg(long)]
        name: String,
    },
    /// Create a durable video encode profile. The target codec is derived from
    /// the encoder; every field is validated against the encoder's capabilities.
    Create(VideoProfileFields),
    /// Replace every mutable field of an existing video encode profile.
    Update(VideoProfileFields),
    /// Soft-retire a video encode profile (hidden from `list`, still resolvable).
    Retire {
        #[arg(long)]
        name: String,
    },
}

#[derive(clap::Args, Debug, Clone)]
pub struct VideoProfileFields {
    #[arg(long)]
    pub name: String,
    #[arg(long)]
    pub encoder: String,
    #[arg(
        long,
        required_unless_present_any = ["cq", "qp", "bitrate_kbps"],
        conflicts_with_all = ["cq", "qp", "bitrate_kbps"]
    )]
    pub crf: Option<u8>,
    #[arg(
        long,
        required_unless_present_any = ["crf", "qp", "bitrate_kbps"],
        conflicts_with_all = ["crf", "qp", "bitrate_kbps"]
    )]
    pub cq: Option<u8>,
    /// Constant quantization parameter, the quality knob of a VAAPI encoder.
    #[arg(
        long,
        required_unless_present_any = ["crf", "cq", "bitrate_kbps"],
        conflicts_with_all = ["crf", "cq", "bitrate_kbps"]
    )]
    pub qp: Option<u8>,
    #[arg(
        long,
        required_unless_present_any = ["crf", "cq", "qp"],
        conflicts_with_all = ["crf", "cq", "qp"]
    )]
    pub bitrate_kbps: Option<u32>,
    /// Speed/quality preset. Required by every encoder that has one and rejected
    /// for an encoder that has none, so it is optional here and validated against
    /// the encoder's capability descriptor.
    #[arg(long)]
    pub preset: Option<String>,
    #[arg(long)]
    pub tune: Option<String>,
    #[arg(long)]
    pub codec_profile: Option<String>,
    #[arg(long)]
    pub codec_level: Option<String>,
    #[arg(long)]
    pub pixel_format: Option<String>,
    #[arg(long)]
    pub max_width: Option<u32>,
    #[arg(long)]
    pub max_height: Option<u32>,
    #[arg(long, default_value = "mkv")]
    pub output_container: String,
    #[arg(long)]
    pub copy_compatible: bool,
    #[arg(long, value_enum, default_value_t = VideoDecodeBackendArg::Software)]
    pub decode: VideoDecodeBackendArg,
    /// `auto` makes a file that is marked interlaced progressive. `film` gives film that was spread
    /// over 29.97 frames per second its own 23.976 pictures per second back.
    #[arg(long, value_enum, default_value_t = DeinterlaceArg::Off)]
    pub deinterlace: DeinterlaceArg,
    #[command(flatten)]
    pub tuning: EncoderTuningFields,
    /// An option of this encoder under its own name, such as `psy-rd=2.0`. Repeat for more.
    #[arg(long = "encoder-option", value_name = "NAME=VALUE", value_parser = parse_encoder_option)]
    pub encoder_options: Vec<(String, String)>,
}

fn parse_encoder_option(text: &str) -> Result<(String, String), String> {
    text.split_once('=')
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .ok_or_else(|| "must be NAME=VALUE".to_owned())
}

#[derive(clap::Args, Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct EncoderTuningFields {
    /// Frames the encoder looks ahead.
    #[arg(long)]
    pub lookahead_frames: Option<u32>,
    /// Most B-frames in a row.
    #[arg(long)]
    pub b_frames: Option<u32>,
    /// Longest distance between keyframes, in seconds.
    #[arg(long)]
    pub keyframe_seconds: Option<u32>,
    /// Highest bitrate. `libx265` also needs `--bufsize-kbps`.
    #[arg(long)]
    pub maxrate_kbps: Option<u32>,
    /// The buffer over which `libx265` measures the highest bitrate.
    #[arg(long, requires = "maxrate_kbps")]
    pub bufsize_kbps: Option<u32>,
    #[arg(long, value_enum)]
    pub adaptive_quantization: Option<AdaptiveQuantizationArg>,
    /// 1 to 15; 8 is the default of the encoder.
    #[arg(long, requires = "adaptive_quantization")]
    pub adaptive_quantization_strength: Option<u32>,
}

impl From<EncoderTuningFields> for voom_core::EncoderTuning {
    fn from(fields: EncoderTuningFields) -> Self {
        Self {
            lookahead_frames: fields.lookahead_frames,
            b_frames: fields.b_frames,
            keyframe_seconds: fields.keyframe_seconds,
            maxrate_kbps: fields.maxrate_kbps,
            bufsize_kbps: fields.bufsize_kbps,
            adaptive_quantization: fields.adaptive_quantization.map(Into::into),
            adaptive_quantization_strength: fields.adaptive_quantization_strength,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum AdaptiveQuantizationArg {
    Off,
    Spatial,
    Temporal,
    Both,
}

impl From<AdaptiveQuantizationArg> for voom_core::AdaptiveQuantization {
    fn from(value: AdaptiveQuantizationArg) -> Self {
        match value {
            AdaptiveQuantizationArg::Off => Self::Off,
            AdaptiveQuantizationArg::Spatial => Self::Spatial,
            AdaptiveQuantizationArg::Temporal => Self::Temporal,
            AdaptiveQuantizationArg::Both => Self::Both,
        }
    }
}

#[derive(Copy, Clone, Debug, Default, ValueEnum, PartialEq, Eq)]
pub enum DeinterlaceArg {
    #[default]
    Off,
    Auto,
    Film,
}

impl From<DeinterlaceArg> for voom_core::DeinterlaceMode {
    fn from(value: DeinterlaceArg) -> Self {
        match value {
            DeinterlaceArg::Off => Self::Off,
            DeinterlaceArg::Auto => Self::Auto,
            DeinterlaceArg::Film => Self::Film,
        }
    }
}

#[derive(Copy, Clone, Debug, Default, ValueEnum, PartialEq, Eq)]
pub enum VideoDecodeBackendArg {
    #[default]
    Software,
    Nvidia,
    Vaapi,
    VideoToolbox,
}

impl From<VideoDecodeBackendArg> for voom_core::VideoDecodeMode {
    fn from(value: VideoDecodeBackendArg) -> Self {
        match value {
            VideoDecodeBackendArg::Software => Self::default(),
            VideoDecodeBackendArg::Nvidia => Self::nvidia(),
            VideoDecodeBackendArg::Vaapi => Self::vaapi(),
            VideoDecodeBackendArg::VideoToolbox => Self::video_toolbox(),
        }
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum ScoringProfileCommand {
    /// Create a quality scoring profile. `--definition` is a JSON object.
    Create {
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 1)]
        version: u32,
        #[arg(long, default_value = "{}")]
        definition: String,
    },
    /// List active quality scoring profiles.
    List,
    /// Show one quality scoring profile by name.
    Show {
        #[arg(long)]
        name: String,
    },
    /// Replace an existing quality scoring profile's version and definition.
    Update {
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 1)]
        version: u32,
        #[arg(long, default_value = "{}")]
        definition: String,
    },
    /// Soft-retire a quality scoring profile (hidden from `list`, still resolvable).
    Retire {
        #[arg(long)]
        name: String,
    },
}
