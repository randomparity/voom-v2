//! Protocol-neutral encoder capability descriptors shared by policy validation,
//! planning, store-backed profile rows, and worker request validation.

use crate::encoder_tuning::{AdaptiveQuantization, TuningSupport};

/// How an encoder spells its speed knob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetDomain {
    /// A fixed named set, e.g. x265 `ultrafast..placebo`.
    Named(&'static [&'static str]),
    /// An inclusive numeric range, e.g. SVT-AV1 `-preset 0..=13`.
    NumericRange { min: u8, max: u8 },
    /// The encoder has no speed knob at all, e.g. `hevc_vaapi` exposes neither
    /// `-preset` nor `-compression_level`.
    None,
}

/// The encoder-specific constant-quality control accepted by a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityDomain {
    /// `FFmpeg`'s codec-independent constant rate factor.
    Crf { min: u8, max: u8 },
    /// NVIDIA's constant-quality target in VBR rate-control mode.
    Cq { min: u8, max: u8 },
    /// VAAPI's constant quantization parameter, used with `-rc_mode CQP`.
    Qp { min: u8, max: u8 },
    /// `VideoToolbox`'s target bitrate in kilobits per second.
    BitrateKbps { min: u32, max: u32 },
}

impl QualityDomain {
    /// The name of the setting in a policy and in an `FFmpeg` command.
    #[must_use]
    pub const fn setting_name(self) -> &'static str {
        match self {
            Self::Crf { .. } => "crf",
            Self::Cq { .. } => "cq",
            Self::Qp { .. } => "qp",
            Self::BitrateKbps { .. } => "bitrate_kbps",
        }
    }
}

/// Whether an encoder executes in software or on a named accelerator backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VideoEncoderBackend {
    Software,
    Nvidia,
    Vaapi,
    VideoToolbox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderDescriptor {
    pub encoder: &'static str,
    pub target_codec: &'static str,
    pub quality_domain: QualityDomain,
    pub backend: VideoEncoderBackend,
    pub preset_domain: PresetDomain,
    pub tunes: &'static [&'static str],
    pub codec_profiles: &'static [&'static str],
    pub codec_levels: &'static [&'static str],
    pub pixel_formats: &'static [&'static str],
    /// 10-bit pixel formats for this encoder (subset of `pixel_formats`).
    pub ten_bit_pixel_formats: &'static [&'static str],
    /// Codec profiles that only allow 8-bit pixel formats.
    pub eight_bit_only_profiles: &'static [&'static str],
    /// Codec profiles that *require* a ten-bit pixel format. Empty for every
    /// encoder whose `pixel_format` names a software format, where `FFmpeg` derives
    /// a workable depth itself; populated only where the field names a hardware
    /// **surface** the encoder receives and cannot convert.
    pub ten_bit_only_profiles: &'static [&'static str],
    /// Pairs each hardware *surface* format in `pixel_formats` with the pixel format a
    /// conforming output file actually carries.
    ///
    /// Empty for a software or NVENC encoder, whose `pixel_formats` already name file
    /// formats. A hardware encoder consumes a surface the file never records: `nv12`
    /// writes `yuv420p` and `p010` writes `yuv420p10le` (issue #409 design §2.2,
    /// measured). Every comparison of a profile's `pixel_format` against an observed
    /// file format must go through this, or a conforming encode looks non-conforming.
    pub surface_output_pixel_formats: &'static [(&'static str, &'static str)],
    /// `libaom-av1` constant-quality mode requires `-b:v 0`.
    pub requires_bitrate_zero: bool,
    /// Whether the encoder writes the `codec_level` it is given. `libaom-av1` ignores it and
    /// picks the level itself, so there the setting is an upper limit (ADR 0165).
    pub writes_requested_level: bool,
    /// Lookahead, B-frames and the other settings of ADR 0170.
    pub tuning: TuningSupport,
}

const X265_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
];

const X265: EncoderDescriptor = EncoderDescriptor {
    encoder: "libx265",
    target_codec: "hevc",
    quality_domain: QualityDomain::Crf { min: 0, max: 51 },
    backend: VideoEncoderBackend::Software,
    preset_domain: PresetDomain::Named(X265_PRESETS),
    tunes: &["psnr", "ssim", "grain", "fastdecode", "zerolatency"],
    // V1: profiles requiring wider chroma/bit-depth deferred until their pixel formats are added.
    codec_profiles: &["main", "main10"],
    codec_levels: &[
        "3.0", "3.1", "4.0", "4.1", "5.0", "5.1", "5.2", "6.0", "6.1", "6.2",
    ],
    pixel_formats: &[
        "yuv420p",
        "yuv420p10le",
        "yuv422p",
        "yuv422p10le",
        "yuv444p",
        "yuv444p10le",
    ],
    ten_bit_pixel_formats: &["yuv420p10le", "yuv422p10le", "yuv444p10le"],
    eight_bit_only_profiles: &["main"],
    ten_bit_only_profiles: &[],
    surface_output_pixel_formats: &[],
    requires_bitrate_zero: false,
    writes_requested_level: true,
    tuning: TuningSupport {
        lookahead_frames: Some((10, 250)),
        b_frames: Some(8),
        keyframe_seconds: true,
        maxrate: true,
        bufsize: true,
        adaptive_quantization: &[AdaptiveQuantization::Off, AdaptiveQuantization::Spatial],
    },
};

const SVTAV1: EncoderDescriptor = EncoderDescriptor {
    encoder: "libsvtav1",
    target_codec: "av1",
    quality_domain: QualityDomain::Crf { min: 0, max: 63 },
    backend: VideoEncoderBackend::Software,
    preset_domain: PresetDomain::NumericRange { min: 0, max: 13 },
    tunes: &["vq", "psnr"],
    codec_profiles: &["main"],
    codec_levels: &["4.0", "4.1", "5.0", "5.1", "6.0", "6.1"],
    pixel_formats: &["yuv420p", "yuv420p10le"],
    ten_bit_pixel_formats: &["yuv420p10le"],
    eight_bit_only_profiles: &[],
    ten_bit_only_profiles: &[],
    surface_output_pixel_formats: &[],
    requires_bitrate_zero: false,
    writes_requested_level: true,
    tuning: TuningSupport {
        // A lookahead of 32 frames or more changes nothing, and a shorter one makes files much
        // larger (SVT-AV1 3.1.2), so it is not offered.
        keyframe_seconds: true,
        maxrate: true,
        ..TuningSupport::NONE
    },
};

const LIBAOM: EncoderDescriptor = EncoderDescriptor {
    encoder: "libaom-av1",
    target_codec: "av1",
    quality_domain: QualityDomain::Crf { min: 0, max: 63 },
    backend: VideoEncoderBackend::Software,
    preset_domain: PresetDomain::NumericRange { min: 0, max: 8 },
    tunes: &["psnr", "ssim"],
    // V1: profiles requiring wider chroma/bit-depth deferred until their pixel formats are added.
    codec_profiles: &["main"],
    codec_levels: &["4.0", "4.1", "5.0", "5.1", "6.0", "6.1"],
    pixel_formats: &["yuv420p", "yuv420p10le"],
    ten_bit_pixel_formats: &["yuv420p10le"],
    eight_bit_only_profiles: &[],
    ten_bit_only_profiles: &[],
    surface_output_pixel_formats: &[],
    requires_bitrate_zero: true,
    writes_requested_level: false,
    tuning: TuningSupport {
        lookahead_frames: Some((10, 48)),
        keyframe_seconds: true,
        ..TuningSupport::NONE
    },
};

const NVIDIA_PRESETS: &[&str] = &["p1", "p2", "p3", "p4", "p5", "p6", "p7"];

const HEVC_NVENC: EncoderDescriptor = EncoderDescriptor {
    encoder: "hevc_nvenc",
    target_codec: "hevc",
    quality_domain: QualityDomain::Cq { min: 1, max: 51 },
    backend: VideoEncoderBackend::Nvidia,
    preset_domain: PresetDomain::Named(NVIDIA_PRESETS),
    tunes: &["hq", "uhq", "ll", "ull", "lossless"],
    codec_profiles: &["main", "main10"],
    codec_levels: &[
        "3.0", "3.1", "4.0", "4.1", "5.0", "5.1", "5.2", "6.0", "6.1", "6.2",
    ],
    pixel_formats: &["yuv420p", "yuv420p10le"],
    ten_bit_pixel_formats: &["yuv420p10le"],
    eight_bit_only_profiles: &["main"],
    ten_bit_only_profiles: &[],
    surface_output_pixel_formats: &[],
    requires_bitrate_zero: true,
    writes_requested_level: true,
    tuning: TuningSupport {
        // NVENC looks at most 31 frames minus the B-frames ahead and ignores the rest.
        lookahead_frames: Some((10, 27)),
        b_frames: Some(4),
        keyframe_seconds: true,
        maxrate: true,
        // With a constant quality NVENC ignores the buffer.
        bufsize: false,
        adaptive_quantization: &[
            AdaptiveQuantization::Off,
            AdaptiveQuantization::Spatial,
            AdaptiveQuantization::Temporal,
            AdaptiveQuantization::Both,
        ],
    },
};

/// `-qp` is `0..52` on this encoder and 0 means auto, so the operator range starts at 1.
/// `-preset` and `-compression_level` do not exist, and `-level` is not offered in this
/// slice. Surfaces are hardware formats only. Measured on the acceptance host recorded
/// in the issue #409 design §2.
const HEVC_VAAPI: EncoderDescriptor = EncoderDescriptor {
    encoder: "hevc_vaapi",
    target_codec: "hevc",
    quality_domain: QualityDomain::Qp { min: 1, max: 52 },
    backend: VideoEncoderBackend::Vaapi,
    preset_domain: PresetDomain::None,
    tunes: &[],
    codec_profiles: &["main", "main10"],
    codec_levels: &[],
    pixel_formats: &["nv12", "p010"],
    ten_bit_pixel_formats: &["p010"],
    eight_bit_only_profiles: &["main"],
    ten_bit_only_profiles: &["main10"],
    surface_output_pixel_formats: &[("nv12", "yuv420p"), ("p010", "yuv420p10le")],
    requires_bitrate_zero: false,
    writes_requested_level: true,
    tuning: TuningSupport::NONE,
};

/// `VideoToolbox` consumes and records the same file formats, so it declares no
/// surface pairing: `pixel_formats` above are already what the output file carries.
const H264_VIDEOTOOLBOX: EncoderDescriptor = EncoderDescriptor {
    encoder: "h264_videotoolbox",
    target_codec: "h264",
    quality_domain: QualityDomain::BitrateKbps {
        min: 1,
        max: u32::MAX,
    },
    backend: VideoEncoderBackend::VideoToolbox,
    preset_domain: PresetDomain::Named(&["default"]),
    tunes: &[],
    codec_profiles: &["high"],
    codec_levels: &["4.1"],
    pixel_formats: &["yuv420p"],
    ten_bit_pixel_formats: &[],
    eight_bit_only_profiles: &["high"],
    ten_bit_only_profiles: &[],
    surface_output_pixel_formats: &[],
    requires_bitrate_zero: false,
    writes_requested_level: true,
    tuning: TuningSupport::NONE,
};

const HEVC_VIDEOTOOLBOX: EncoderDescriptor = EncoderDescriptor {
    encoder: "hevc_videotoolbox",
    target_codec: "hevc",
    quality_domain: QualityDomain::BitrateKbps {
        min: 1,
        max: u32::MAX,
    },
    backend: VideoEncoderBackend::VideoToolbox,
    preset_domain: PresetDomain::Named(&["default"]),
    tunes: &[],
    codec_profiles: &["main", "main10"],
    codec_levels: &[],
    pixel_formats: &["yuv420p", "yuv420p10le"],
    ten_bit_pixel_formats: &["yuv420p10le"],
    eight_bit_only_profiles: &["main"],
    ten_bit_only_profiles: &[],
    surface_output_pixel_formats: &[],
    requires_bitrate_zero: false,
    writes_requested_level: true,
    tuning: TuningSupport::NONE,
};

const DESCRIPTORS: &[EncoderDescriptor] = &[
    X265,
    SVTAV1,
    LIBAOM,
    HEVC_NVENC,
    HEVC_VAAPI,
    H264_VIDEOTOOLBOX,
    HEVC_VIDEOTOOLBOX,
];

pub const NVIDIA_VIDEO_DECODERS: &[(&str, &str)] = &[
    ("h264", "h264_cuvid"),
    ("hevc", "hevc_cuvid"),
    ("av1", "av1_cuvid"),
];

/// Codecs VAAPI can decode in hardware. A flat list, not `NVIDIA_VIDEO_DECODERS`'
/// `(codec, decoder)` pairs: VAAPI decode is selected by `-hwaccel vaapi` and the
/// codec's own decoder, so there is no per-codec decoder name to carry.
pub const VAAPI_VIDEO_DECODERS: &[&str] = &["h264", "hevc", "av1"];

#[must_use]
pub fn encoder_descriptor(encoder: &str) -> Option<&'static EncoderDescriptor> {
    DESCRIPTORS.iter().find(|d| d.encoder == encoder)
}

#[must_use]
pub fn nvidia_decoder_for_video_codec(codec: &str) -> Option<&'static str> {
    let codec = if codec.eq_ignore_ascii_case("h265") {
        "hevc"
    } else {
        codec
    };
    NVIDIA_VIDEO_DECODERS
        .iter()
        .find(|(candidate, _)| codec.eq_ignore_ascii_case(candidate))
        .map(|(_, decoder)| *decoder)
}

/// The canonical `VAAPI_VIDEO_DECODERS` codec a source codec name decodes as, or
/// `None` when VAAPI cannot decode it.
///
/// The counterpart of [`nvidia_decoder_for_video_codec`], and it normalizes the same
/// `h265` alias. It returns a codec rather than a decoder name because VAAPI decode
/// is selected by `-hwaccel vaapi` plus the codec's own decoder, so there is no
/// per-codec decoder name to return.
#[must_use]
pub fn vaapi_video_decode_codec(codec: &str) -> Option<&'static str> {
    let codec = if codec.eq_ignore_ascii_case("h265") {
        "hevc"
    } else {
        codec
    };
    VAAPI_VIDEO_DECODERS
        .iter()
        .copied()
        .find(|candidate| codec.eq_ignore_ascii_case(candidate))
}

/// The bit depth a pixel format carries, or `None` for one this slice does not map.
///
/// Deliberately maps **both** vocabularies: the file formats a probe reports
/// (`yuv420p`, `yuv420p10le`) and the surface formats a hardware profile names
/// (`nv12`, `p010`). Depth is the only property the two share, which is what lets a
/// surface be compared against a source at all. `p010` is VAAPI's spelling of the
/// surface `p010le` names.
///
/// It lives here because the planner and the worker must answer this identically.
/// Each held its own copy of this table, and a format added to one but not the other
/// would have put them back into exactly the disagreement that gate ordering already
/// had to be fixed for twice.
#[must_use]
pub const fn video_pixel_format_depth(pixel_format: &str) -> Option<u8> {
    match pixel_format.as_bytes() {
        b"yuv420p" | b"nv12" => Some(8),
        b"yuv420p10le" | b"p010le" | b"p010" => Some(10),
        _ => None,
    }
}

/// Bits per sample of an `FFmpeg` pixel format, as a fact about a file. Unlike [`video_pixel_format_depth`] it says nothing about what VOOM can encode.
#[must_use]
pub fn pixel_format_bit_depth(pixel_format: &str) -> Option<u8> {
    let name = pixel_format
        .strip_suffix("le")
        .or_else(|| pixel_format.strip_suffix("be"))
        .unwrap_or(pixel_format);
    match name {
        "nv12" | "nv21" | "nv16" | "nv24" | "nv42" | "gray" | "ya8" | "pal8" | "yuyv422"
        | "uyvy422" | "yvyu422" | "rgb24" | "bgr24" | "rgba" | "bgra" | "argb" | "abgr"
        | "rgb0" | "bgr0" | "0rgb" | "0bgr" => return Some(8),
        "nv20" | "y210" | "x2rgb10" | "x2bgr10" | "xv30" => return Some(10),
        "y212" | "xv36" => return Some(12),
        "ya16" | "rgb48" | "bgr48" | "rgba64" | "bgra64" => return Some(16),
        _ => {}
    }
    let digits = if let Some(semi_planar) = name.strip_prefix('p') {
        // p010, p210, p416: chroma layout, then the depth.
        semi_planar.get(1..).filter(|rest| rest.len() == 2)?
    } else if let Some(gray) = name.strip_prefix("gray") {
        gray
    } else if name.starts_with("yuv") || name.starts_with("gbr") {
        let (_, depth) = name.rsplit_once('p')?;
        if depth.is_empty() {
            return Some(8);
        }
        depth
    } else {
        return None;
    };
    digits
        .parse()
        .ok()
        .filter(|depth| matches!(depth, 9 | 10 | 12 | 14 | 16))
}

/// The level of a video stream in tenths (`51` for 5.1). `level` is either the operator's form
/// (`5.1`) or the number `ffprobe` reports, whose scale depends on the codec: 153 for HEVC, 51
/// for H.264 and 13 for AV1.
#[must_use]
pub fn codec_level_tenths(codec: &str, level: &str) -> Option<u32> {
    let level = level.trim();
    if let Some((major, minor)) = level.split_once('.') {
        let minor = minor.parse().ok().filter(|minor| *minor < 10)?;
        return major
            .parse::<u32>()
            .ok()?
            .checked_mul(10)?
            .checked_add(minor);
    }
    let number: u32 = level.parse().ok()?;
    match crate::canonical_video_codec(codec)? {
        "hevc" => (number > 0 && number.is_multiple_of(3)).then_some(number / 3),
        "h264" => (number > 0).then_some(number),
        // AV1 numbers its levels 0..=23 for 2.0..=7.3; 31 means no level.
        "av1" => (number <= 23).then_some((number / 4 + 2) * 10 + number % 4),
        _ => None,
    }
}

impl EncoderDescriptor {
    #[must_use]
    pub const fn accepts_crf(&self, crf: u8) -> bool {
        let QualityDomain::Crf { min, max } = self.quality_domain else {
            return false;
        };
        crf >= min && crf <= max
    }

    #[must_use]
    pub const fn accepts_cq(&self, cq: u8) -> bool {
        let QualityDomain::Cq { min, max } = self.quality_domain else {
            return false;
        };
        cq >= min && cq <= max
    }

    #[must_use]
    pub const fn accepts_qp(&self, qp: u8) -> bool {
        let QualityDomain::Qp { min, max } = self.quality_domain else {
            return false;
        };
        qp >= min && qp <= max
    }

    #[must_use]
    pub const fn accepts_bitrate_kbps(&self, bitrate_kbps: u32) -> bool {
        let QualityDomain::BitrateKbps { min, max } = self.quality_domain else {
            return false;
        };
        bitrate_kbps >= min && bitrate_kbps <= max
    }

    #[must_use]
    pub fn accepts_preset(&self, preset: &str) -> bool {
        match self.preset_domain {
            PresetDomain::Named(set) => set.contains(&preset),
            PresetDomain::NumericRange { min, max } => preset
                .parse::<u8>()
                .is_ok_and(|value| value >= min && value <= max),
            PresetDomain::None => false,
        }
    }

    #[must_use]
    pub fn accepts_tune(&self, tune: &str) -> bool {
        self.tunes.contains(&tune)
    }

    #[must_use]
    pub fn accepts_codec_profile(&self, profile: &str) -> bool {
        self.codec_profiles.contains(&profile)
    }

    #[must_use]
    pub fn accepts_codec_level(&self, level: &str) -> bool {
        self.codec_levels.contains(&level)
    }

    #[must_use]
    pub fn accepts_pixel_format(&self, pixel_format: &str) -> bool {
        self.pixel_formats.contains(&pixel_format)
    }

    /// The pixel format a conforming output file carries for `pixel_format`.
    ///
    /// For a software or NVENC encoder this is `pixel_format` itself. For a hardware
    /// encoder it is the file format the named surface writes, and `None` means the
    /// surface has no recorded output format — which cannot happen for a
    /// descriptor-validated profile, because every entry in `pixel_formats` is mapped
    /// (enforced by test), so it is a loud signal that a surface was added without
    /// recording what it writes.
    #[must_use]
    pub fn output_pixel_format<'a>(&self, pixel_format: &'a str) -> Option<&'a str> {
        if self.surface_output_pixel_formats.is_empty() {
            return Some(pixel_format);
        }
        self.surface_output_pixel_formats
            .iter()
            .find(|(surface, _)| *surface == pixel_format)
            .map(|(_, output)| *output)
    }

    /// A 10-bit pixel format is incompatible with an 8-bit-only codec profile.
    #[must_use]
    pub fn pixel_format_compatible_with_profile(
        &self,
        pixel_format: &str,
        codec_profile: Option<&str>,
    ) -> bool {
        let Some(profile) = codec_profile else {
            return true;
        };
        if !self.eight_bit_only_profiles.contains(&profile) {
            return true;
        }
        !self.ten_bit_pixel_formats.contains(&pixel_format)
    }

    /// The ten-bit direction of [`Self::pixel_format_compatible_with_profile`].
    ///
    /// Where `pixel_format` names a hardware surface it is the depth the encoder
    /// receives and cannot convert, so a ten-bit-only `codec_profile` over an
    /// eight-bit surface always fails at execution — as does one over *no* surface,
    /// which resolves to the eight-bit default. `hevc_vaapi` answers both with
    /// `No usable encoding profile found`, verified on the acceptance device.
    ///
    /// Encoders declaring no ten-bit-only profiles are unaffected.
    #[must_use]
    pub fn profile_requires_ten_bit_pixel_format(
        &self,
        codec_profile: Option<&str>,
        pixel_format: Option<&str>,
    ) -> bool {
        let Some(profile) = codec_profile else {
            return true;
        };
        if !self.ten_bit_only_profiles.contains(&profile) {
            return true;
        }
        pixel_format.is_some_and(|format| self.ten_bit_pixel_formats.contains(&format))
    }
}

#[cfg(test)]
#[path = "encoder_caps_test.rs"]
mod tests;
