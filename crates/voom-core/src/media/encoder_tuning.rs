//! Encoder settings that mean the same on every encoder that supports them (ADR 0170).

use serde::{Deserialize, Serialize};

use crate::encoder_caps::EncoderDescriptor;

/// Keyframe distances that a policy may ask for, in seconds.
const KEYFRAME_SECONDS: (u32, u32) = (1, 60);
/// SVT-AV1 refuses more than 100,000 kilobits per second.
const MAXRATE_KBPS: (u32, u32) = (100, 100_000);
const STRENGTH: (u32, u32) = (1, 15);
/// The strength that equals the default of every encoder.
pub const DEFAULT_ADAPTIVE_QUANTIZATION_STRENGTH: u32 = 8;

/// Where the encoder spends more bits than its plain rate control would.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdaptiveQuantization {
    Off,
    /// Within a picture.
    Spatial,
    /// Between pictures.
    Temporal,
    Both,
}

impl AdaptiveQuantization {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Spatial => "spatial",
            Self::Temporal => "temporal",
            Self::Both => "both",
        }
    }

    #[must_use]
    pub const fn is_spatial(self) -> bool {
        matches!(self, Self::Spatial | Self::Both)
    }

    #[must_use]
    pub const fn is_temporal(self) -> bool {
        matches!(self, Self::Temporal | Self::Both)
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" => Ok(Self::Off),
            "spatial" => Ok(Self::Spatial),
            "temporal" => Ok(Self::Temporal),
            "both" => Ok(Self::Both),
            _ => Err(format!(
                "adaptive_quantization must be `off`, `spatial`, `temporal` or `both`, not `{value}`"
            )),
        }
    }
}

/// What one encoder supports. Every entry changed the video and passed a real encode before it was added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuningSupport {
    /// Smallest and largest `lookahead_frames`.
    pub lookahead_frames: Option<(u32, u32)>,
    /// Largest `b_frames`.
    pub b_frames: Option<u32>,
    pub keyframe_seconds: bool,
    pub maxrate: bool,
    /// Whether `bufsize_kbps` changes anything. If so, it is needed with `maxrate_kbps`.
    pub bufsize: bool,
    pub adaptive_quantization: &'static [AdaptiveQuantization],
}

impl TuningSupport {
    pub(crate) const NONE: Self = Self {
        lookahead_frames: None,
        b_frames: None,
        keyframe_seconds: false,
        maxrate: false,
        bufsize: false,
        adaptive_quantization: &[],
    };
}

/// Absent settings leave the choice to the encoder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncoderTuning {
    /// Frames the encoder looks ahead before it decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookahead_frames: Option<u32>,
    /// Most B-frames in a row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b_frames: Option<u32>,
    /// Longest distance between keyframes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyframe_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maxrate_kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bufsize_kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive_quantization: Option<AdaptiveQuantization>,
    /// 1 to 15 on every encoder; 8 is the encoder's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive_quantization_strength: Option<u32>,
}

impl EncoderTuning {
    /// The names of the settings in a policy.
    pub const KEYS: [&'static str; 7] = [
        "lookahead_frames",
        "b_frames",
        "keyframe_seconds",
        "maxrate_kbps",
        "bufsize_kbps",
        "adaptive_quantization",
        "adaptive_quantization_strength",
    ];

    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Reads the settings from their text; `value` returns the text of one of [`Self::KEYS`].
    ///
    /// # Errors
    /// Returns `Err` for a value that is not a whole number or not a known word.
    pub fn from_text(value: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let number = |key: &str| {
            value(key)
                .map(|text| {
                    text.parse::<u32>()
                        .map_err(|_| format!("{key} must be a whole number, not `{text}`"))
                })
                .transpose()
        };
        Ok(Self {
            lookahead_frames: number("lookahead_frames")?,
            b_frames: number("b_frames")?,
            keyframe_seconds: number("keyframe_seconds")?,
            maxrate_kbps: number("maxrate_kbps")?,
            bufsize_kbps: number("bufsize_kbps")?,
            adaptive_quantization: value("adaptive_quantization")
                .map(|text| AdaptiveQuantization::parse(&text))
                .transpose()?,
            adaptive_quantization_strength: number("adaptive_quantization_strength")?,
        })
    }

    /// The settings that are set, as `name=value`, in a fixed order. Part of the durable ID of an
    /// inline profile, so the text of an existing setting never changes.
    #[must_use]
    pub fn parts(&self) -> Vec<String> {
        [
            self.lookahead_frames.map(|value| value.to_string()),
            self.b_frames.map(|value| value.to_string()),
            self.keyframe_seconds.map(|value| value.to_string()),
            self.maxrate_kbps.map(|value| value.to_string()),
            self.bufsize_kbps.map(|value| value.to_string()),
            self.adaptive_quantization
                .map(|value| value.as_str().to_owned()),
            self.adaptive_quantization_strength
                .map(|value| value.to_string()),
        ]
        .into_iter()
        .zip(Self::KEYS)
        .filter_map(|(value, key)| value.map(|value| format!("{key}={value}")))
        .collect()
    }

    /// `keyframe_seconds` in frames of a source with this frame rate.
    #[must_use]
    pub fn keyframe_frames(&self, rate: (u64, u64)) -> Option<u64> {
        let (numerator, denominator) = rate;
        let frames = u64::from(self.keyframe_seconds?).checked_mul(numerator)?;
        let rounded = frames
            .checked_add(denominator / 2)?
            .checked_div(denominator)?;
        Some(rounded.max(1))
    }

    /// Checks the settings against the encoder and against each other.
    ///
    /// # Errors
    /// Returns the reason for the first setting that this encoder cannot use.
    pub fn validate(
        &self,
        descriptor: &EncoderDescriptor,
        preset: Option<&str>,
        tune: Option<&str>,
        codec_level: Option<&str>,
    ) -> Result<(), String> {
        let encoder = descriptor.encoder;
        let support = &descriptor.tuning;
        check_range(
            encoder,
            "lookahead_frames",
            self.lookahead_frames,
            support.lookahead_frames,
        )?;
        check_range(
            encoder,
            "b_frames",
            self.b_frames,
            support.b_frames.map(|most| (0, most)),
        )?;
        check_range(
            encoder,
            "keyframe_seconds",
            self.keyframe_seconds,
            support.keyframe_seconds.then_some(KEYFRAME_SECONDS),
        )?;
        self.validate_maxrate(descriptor)?;
        self.validate_adaptive_quantization(descriptor)?;
        match encoder {
            "libx265" => {
                self.validate_level(codec_level, |(_, high_tier)| high_tier)?;
                self.validate_x265_frames(preset, tune)
            }
            "hevc_nvenc" => {
                self.validate_level(codec_level, |(main_tier, _)| main_tier)?;
                self.validate_nvenc_tune(tune)
            }
            _ => Ok(()),
        }
    }

    fn validate_maxrate(&self, descriptor: &EncoderDescriptor) -> Result<(), String> {
        let limits = descriptor.tuning.maxrate.then_some(MAXRATE_KBPS);
        check_range(
            descriptor.encoder,
            "maxrate_kbps",
            self.maxrate_kbps,
            limits,
        )?;
        match (self.maxrate_kbps, self.bufsize_kbps) {
            (_, Some(_)) if !descriptor.tuning.bufsize => Err(format!(
                "bufsize_kbps is not supported by `{}`, which chooses the buffer itself",
                descriptor.encoder
            )),
            (Some(_), None) if !descriptor.tuning.bufsize => Ok(()),
            (None, None) => Ok(()),
            (Some(maxrate), Some(bufsize)) => {
                if bufsize < maxrate.div_ceil(2) || bufsize > maxrate * 10 {
                    return Err(format!(
                        "bufsize_kbps `{bufsize}` must be between half of maxrate_kbps and ten \
                         times maxrate_kbps"
                    ));
                }
                Ok(())
            }
            _ => Err("maxrate_kbps and bufsize_kbps must be set together".to_owned()),
        }
    }

    fn validate_adaptive_quantization(&self, descriptor: &EncoderDescriptor) -> Result<(), String> {
        let encoder = descriptor.encoder;
        if let Some(mode) = self.adaptive_quantization
            && !descriptor.tuning.adaptive_quantization.contains(&mode)
        {
            return Err(format!(
                "adaptive_quantization `{}` is not supported by `{encoder}`",
                mode.as_str()
            ));
        }
        let Some(strength) = self.adaptive_quantization_strength else {
            return Ok(());
        };
        if !self
            .adaptive_quantization
            .is_some_and(AdaptiveQuantization::is_spatial)
        {
            return Err(
                "adaptive_quantization_strength needs adaptive_quantization `spatial` or `both`"
                    .to_owned(),
            );
        }
        check_range(
            encoder,
            "adaptive_quantization_strength",
            Some(strength),
            Some(STRENGTH),
        )
    }

    /// Above the limit of the level libx265 lowers the value and NVENC stops.
    fn validate_level(
        &self,
        codec_level: Option<&str>,
        tier: impl Fn((u32, u32)) -> u32,
    ) -> Result<(), String> {
        let Some((level, limits)) =
            codec_level.and_then(|level| Some((level, hevc_level_kbps(level)?)))
        else {
            return Ok(());
        };
        let most = tier(limits);
        for (key, value) in [
            ("maxrate_kbps", self.maxrate_kbps),
            ("bufsize_kbps", self.bufsize_kbps),
        ] {
            if let Some(value) = value.filter(|value| *value > most) {
                return Err(format!(
                    "{key} `{value}` is above {most}, the limit of codec_level `{level}`"
                ));
            }
        }
        Ok(())
    }

    /// Refuses frame settings that libx265 stops on or ignores.
    fn validate_x265_frames(&self, preset: Option<&str>, tune: Option<&str>) -> Result<(), String> {
        let b_frames = self.b_frames.unwrap_or(0);
        if tune == Some("zerolatency") && b_frames > 0 {
            return Err("b_frames cannot be combined with tune `zerolatency`".to_owned());
        }
        // It stops when it does not look further ahead than it may place B-frames.
        if preset == Some("ultrafast") && b_frames >= 5 && self.lookahead_frames.is_none() {
            return Err(format!(
                "b_frames `{b_frames}` needs lookahead_frames with preset `ultrafast`, which looks \
                 only 5 frames ahead"
            ));
        }
        // These turn off what uses the lookahead, except the bit-rate ceiling: `grain` leaves only
        // the placement of B-frames, which the presets from `medium` on decide with it.
        let ignores_lookahead = match tune {
            Some("zerolatency") => true,
            Some("grain") => {
                self.b_frames == Some(0)
                    || preset.is_some_and(|preset| {
                        ["ultrafast", "superfast", "veryfast", "faster", "fast"].contains(&preset)
                    })
            }
            _ => false,
        };
        if ignores_lookahead && self.lookahead_frames.is_some() && self.maxrate_kbps.is_none() {
            return Err(format!(
                "lookahead_frames has little or no effect with tune `{}` and these settings unless \
                 maxrate_kbps is set",
                tune.unwrap_or_default()
            ));
        }
        Ok(())
    }

    fn validate_nvenc_tune(&self, tune: Option<&str>) -> Result<(), String> {
        let refused = match tune {
            // `uhq` chooses these itself: it stops on some values and ignores others.
            Some("uhq") => [
                ("lookahead_frames", self.lookahead_frames.is_some()),
                ("b_frames", self.b_frames.is_some()),
                (
                    "adaptive_quantization",
                    self.adaptive_quantization.is_some(),
                ),
            ],
            // Lossless video has no bits to move around and cannot keep a ceiling.
            Some("lossless") => [
                ("maxrate_kbps", self.maxrate_kbps.is_some()),
                ("bufsize_kbps", self.bufsize_kbps.is_some()),
                (
                    "adaptive_quantization",
                    self.adaptive_quantization
                        .is_some_and(|mode| mode != AdaptiveQuantization::Off),
                ),
            ],
            _ => return Ok(()),
        };
        match refused.into_iter().find(|(_, set)| *set) {
            Some((key, _)) => Err(format!(
                "{key} cannot be combined with tune `{}` on `hevc_nvenc`",
                tune.unwrap_or_default()
            )),
            None => Ok(()),
        }
    }
}

/// Highest bit rate, and the equal highest buffer, of an HEVC level in the Main and the High tier.
fn hevc_level_kbps(level: &str) -> Option<(u32, u32)> {
    Some(match level {
        "3.0" => (6_000, 6_000),
        "3.1" => (10_000, 10_000),
        "4.0" => (12_000, 30_000),
        "4.1" => (20_000, 50_000),
        "5.0" => (25_000, 100_000),
        "5.1" => (40_000, 160_000),
        "5.2" | "6.0" => (60_000, 240_000),
        "6.1" => (120_000, 480_000),
        "6.2" => (240_000, 800_000),
        _ => return None,
    })
}

fn check_range(
    encoder: &str,
    key: &str,
    value: Option<u32>,
    limits: Option<(u32, u32)>,
) -> Result<(), String> {
    let Some(value) = value else { return Ok(()) };
    let Some((least, most)) = limits else {
        return Err(format!("{key} is not supported by `{encoder}`"));
    };
    if value < least || value > most {
        return Err(format!(
            "{key} `{value}` must be between {least} and {most} for `{encoder}`"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "encoder_tuning_test.rs"]
mod tests;
