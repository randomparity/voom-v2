//! Options of one encoder that a policy may set under the encoder's own name (ADR 0171).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::encoder_tuning::{AdaptiveQuantization, EncoderTuning};

/// Option names and values, sorted by name. Absent options leave the choice to the encoder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EncoderOptions(BTreeMap<String, String>);

/// The other settings of a profile that decide whether an option can do anything.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncoderOptionContext<'a> {
    pub preset: Option<&'a str>,
    pub tune: Option<&'a str>,
    pub tuning: EncoderTuning,
}

/// The values an option takes. No kind admits `:` or `=`, which separate options in the argument
/// that carries them.
#[derive(Debug, Clone, Copy)]
enum Values {
    /// `0` or `1`.
    Flag,
    Whole(i32, i32),
    Decimal(f64, f64),
    /// Two whole numbers in this range with a comma between them.
    Pair(i32, i32),
    OneOf(&'static [&'static str]),
}

impl Values {
    fn accept(self, text: &str) -> bool {
        match self {
            Self::Flag => matches!(text, "0" | "1"),
            Self::Whole(least, most) => {
                whole(text).is_some_and(|value| (least..=most).contains(&value))
            }
            Self::Decimal(least, most) => {
                decimal(text).is_some_and(|value| (least..=most).contains(&value))
            }
            Self::Pair(least, most) => text.split_once(',').is_some_and(|(first, second)| {
                [first, second]
                    .into_iter()
                    .all(|part| whole(part).is_some_and(|value| (least..=most).contains(&value)))
            }),
            Self::OneOf(words) => words.contains(&text),
        }
    }

    fn describe(self) -> String {
        match self {
            Self::Flag => "0 or 1".to_owned(),
            Self::Whole(least, most) => format!("a whole number from {least} to {most}"),
            Self::Decimal(least, most) => format!("a number from {least:?} to {most:?}"),
            Self::Pair(least, most) => {
                format!("two whole numbers from {least} to {most}, such as `1,-1`")
            }
            Self::OneOf(words) => format!("one of {}", quoted(words)),
        }
    }
}

/// Digits with an optional minus sign. `parse` alone would also take `+1`.
fn whole(text: &str) -> Option<i32> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let plain = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    plain.then(|| text.parse().ok()).flatten()
}

/// Digits with an optional fraction. `parse` alone would also take `1e1`, `inf` and `nan`.
fn decimal(text: &str) -> Option<f64> {
    let (units, fraction) = text.split_once('.').unwrap_or((text, "0"));
    let plain = [units, fraction]
        .into_iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    plain.then(|| text.parse().ok()).flatten()
}

struct EncoderOption {
    name: &'static str,
    values: Values,
    /// The encoder ignores the option unless this other option has one of these values.
    needs: Option<(&'static str, &'static [&'static str])>,
}

const fn option(name: &'static str, values: Values) -> EncoderOption {
    EncoderOption {
        name,
        values,
        needs: None,
    }
}

const fn dependent(
    name: &'static str,
    values: Values,
    other: &'static str,
    allowed: &'static [&'static str],
) -> EncoderOption {
    EncoderOption {
        name,
        values,
        needs: Some((other, allowed)),
    }
}

// Real encodes with both ends of every range below had no complaint from the encoder, and at least one
// of them changed the video. An option is added only after the same test (ADR 0171).

const LIBX265: &[EncoderOption] = &[
    dependent("amp", Values::Flag, "rect", &["1"]),
    option("aq-motion", Values::Flag),
    option("b-adapt", Values::Whole(0, 2)),
    option("b-intra", Values::Flag),
    option("b-pyramid", Values::Flag),
    option("cbqpoffs", Values::Whole(-12, 12)),
    option("crqpoffs", Values::Whole(-12, 12)),
    option("ctu", Values::OneOf(&["32", "64"])),
    option("cutree", Values::Flag),
    option("deblock", Values::Pair(-6, 6)),
    option("early-skip", Values::Flag),
    option("fast-intra", Values::Flag),
    dependent("limit-modes", Values::Flag, "rect", &["1"]),
    option("limit-refs", Values::Whole(0, 3)),
    option("max-merge", Values::Whole(1, 5)),
    option(
        "me",
        Values::OneOf(&["dia", "hex", "umh", "star", "sea", "full"]),
    ),
    option("merange", Values::Whole(0, 256)),
    option("nr-inter", Values::Whole(0, 2000)),
    option("nr-intra", Values::Whole(0, 2000)),
    option("pbratio", Values::Decimal(1.0, 2.0)),
    option("psy-rd", Values::Decimal(0.0, 5.0)),
    dependent(
        "psy-rdoq",
        Values::Decimal(0.0, 50.0),
        "rdoq-level",
        &["1", "2"],
    ),
    option("qcomp", Values::Decimal(0.5, 1.0)),
    option("qg-size", Values::OneOf(&["8", "16", "32", "64"])),
    option("rc-grain", Values::Flag),
    option("rd", Values::Whole(1, 6)),
    option("rdoq-level", Values::Whole(0, 2)),
    option("rect", Values::Flag),
    option("ref", Values::Whole(1, 6)),
    option("rskip", Values::Whole(0, 2)),
    option("sao", Values::Flag),
    option("scenecut", Values::Whole(0, 100)),
    option("ssim-rd", Values::Flag),
    option("strong-intra-smoothing", Values::Flag),
    option("subme", Values::Whole(0, 7)),
    option("tskip", Values::Flag),
    option("tu-inter-depth", Values::Whole(1, 4)),
    option("tu-intra-depth", Values::Whole(1, 4)),
    option("weightb", Values::Flag),
    option("weightp", Values::Flag),
];

const LIBSVTAV1: &[EncoderOption] = &[
    option("enable-cdef", Values::Flag),
    option("enable-dlf", Values::Flag),
    option("enable-overlays", Values::Flag),
    option("enable-qm", Values::Flag),
    option("enable-restoration", Values::Flag),
    option("enable-tf", Values::Whole(0, 2)),
    option("enable-variance-boost", Values::Flag),
    option("fast-decode", Values::Whole(0, 2)),
    option("film-grain", Values::Whole(0, 50)),
    dependent("film-grain-denoise", Values::Flag, "film-grain", &[]),
    option("hierarchical-levels", Values::Whole(2, 5)),
    option("luminance-qp-bias", Values::Whole(0, 100)),
    dependent("qm-max", Values::Whole(0, 15), "enable-qm", &["1"]),
    dependent("qm-min", Values::Whole(0, 15), "enable-qm", &["1"]),
    option("scm", Values::Whole(0, 2)),
    option("sharpness", Values::Whole(-7, 7)),
    option("startup-mg-size", Values::OneOf(&["0", "2", "3", "4"])),
    option("tf-strength", Values::Whole(0, 4)),
    option("tile-columns", Values::Whole(0, 4)),
    option("tile-rows", Values::Whole(0, 5)),
    dependent(
        "variance-boost-strength",
        Values::Whole(1, 4),
        "enable-variance-boost",
        &["1"],
    ),
    dependent(
        "variance-octile",
        Values::Whole(1, 8),
        "enable-variance-boost",
        &["1"],
    ),
];

const LIBAOM_AV1: &[EncoderOption] = &[
    option("aq-mode", Values::Whole(0, 3)),
    option("arnr-maxframes", Values::Whole(0, 15)),
    option("arnr-strength", Values::Whole(0, 6)),
    option("deltaq-mode", Values::Flag),
    option("denoise-noise-level", Values::Whole(0, 50)),
    option("enable-cdef", Values::Flag),
    option("enable-chroma-deltaq", Values::Flag),
    option("enable-keyframe-filtering", Values::Whole(0, 2)),
    option("enable-qm", Values::Flag),
    dependent("qm-max", Values::Whole(0, 15), "enable-qm", &["1"]),
    dependent("qm-min", Values::Whole(0, 15), "enable-qm", &["1"]),
    option("quant-b-adapt", Values::Flag),
    option("sharpness", Values::Whole(0, 7)),
    option("tile-columns", Values::Whole(0, 4)),
    option("tile-rows", Values::Whole(0, 4)),
];

const HEVC_NVENC: &[EncoderOption] = &[
    option("b_ref_mode", Values::OneOf(&["disabled", "each", "middle"])),
    option("dpb_size", Values::Whole(1, 16)),
    option("multipass", Values::OneOf(&["disabled", "qres", "fullres"])),
    option("refs", Values::Whole(1, 4)),
    option("unidir_b", Values::Flag),
];

fn offered(encoder: &str) -> &'static [EncoderOption] {
    match encoder {
        "libx265" => LIBX265,
        "libsvtav1" => LIBSVTAV1,
        "libaom-av1" => LIBAOM_AV1,
        "hevc_nvenc" => HEVC_NVENC,
        _ => &[],
    }
}

/// Names that a profile setting already controls, with that setting.
const NAMED_SETTINGS: &[(&str, &[&str])] = &[
    (
        "adaptive_quantization",
        &["aq-mode", "spatial-aq", "temporal-aq"],
    ),
    ("adaptive_quantization_strength", &["aq-strength"]),
    ("b_frames", &["bframes", "bf"]),
    ("bitrate_kbps", &["bitrate", "b", "tbr", "rc"]),
    ("bufsize_kbps", &["vbv-bufsize", "bufsize"]),
    ("codec_level", &["level", "level-idc"]),
    ("codec_profile", &["profile"]),
    ("cq", &["cq"]),
    ("crf", &["crf"]),
    ("keyframe_seconds", &["keyint", "g"]),
    (
        "lookahead_frames",
        &["lookahead", "rc-lookahead", "lag-in-frames"],
    ),
    ("maxrate_kbps", &["vbv-maxrate", "maxrate", "mbr"]),
    ("pixel_format", &["pix-fmt", "input-depth", "output-depth"]),
    ("preset", &["preset", "cpu-used"]),
    ("qp", &["qp"]),
    ("tune", &["tune"]),
];

const FILE_OPTIONS: &[&str] = &[
    "analysis-load",
    "analysis-reuse-file",
    "analysis-save",
    "csv",
    "dhdr10-info",
    "dolby-vision-rpu",
    "fgs-table",
    "film-grain-table",
    "input",
    "lambda-file",
    "log-file",
    "output",
    "passlogfile",
    "qpfile",
    "recon",
    "roi-map-file",
    "scaling-list",
    "stat-file",
    "stats",
    "vmaf-model-path",
    "zonefile",
];

impl EncoderOptions {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Collects options that a user wrote down.
    ///
    /// # Errors
    /// Returns `Err` when a name occurs twice.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Result<Self, String> {
        let mut options = BTreeMap::new();
        for (name, value) in pairs {
            if options.contains_key(&name) {
                return Err(format!("encoder option `{name}` is set twice"));
            }
            options.insert(name, value);
        }
        Ok(Self(options))
    }

    /// The options as `option:name=value`. Part of the durable ID of an inline profile, so this
    /// text never changes.
    #[must_use]
    pub fn parts(&self) -> Vec<String> {
        self.iter()
            .map(|(name, value)| format!("option:{name}={value}"))
            .collect()
    }

    /// Checks every option against the list of the encoder.
    ///
    /// # Errors
    /// Returns the reason for the first option that this encoder is not offered.
    pub fn validate(&self, encoder: &str, context: EncoderOptionContext<'_>) -> Result<(), String> {
        let offered = offered(encoder);
        for (name, value) in self.iter() {
            let Some(option) = offered.iter().find(|option| option.name == name) else {
                return Err(refusal(encoder, name, offered));
            };
            if !option.values.accept(value) {
                return Err(format!(
                    "encoder option `{name}` of `{encoder}` must be {}, not `{value}`",
                    option.values.describe()
                ));
            }
            self.validate_needs(option)?;
        }
        self.validate_effect(encoder, context)
    }

    /// Refuses options that change nothing with the other settings of the profile. The encoders
    /// say nothing about these, so the test encode cannot find them.
    fn validate_effect(
        &self,
        encoder: &str,
        context: EncoderOptionContext<'_>,
    ) -> Result<(), String> {
        let EncoderOptionContext {
            preset,
            tune,
            tuning,
        } = context;
        let (names, reason): (&[&str], &str) = match encoder {
            "libx265" if tune == Some("zerolatency") => (
                &[
                    "aq-motion",
                    "b-adapt",
                    "b-intra",
                    "b-pyramid",
                    "cutree",
                    "pbratio",
                    "scenecut",
                ],
                "with tune `zerolatency`",
            ),
            "libx265" if tuning.b_frames == Some(0) => (
                &["b-adapt", "b-intra", "b-pyramid", "pbratio", "scenecut"],
                "with b_frames `0`",
            ),
            "libx265"
                if tune == Some("grain")
                    && self.get("cutree") != Some("1")
                    && !tuning
                        .adaptive_quantization
                        .is_some_and(AdaptiveQuantization::is_spatial) =>
            {
                (
                    &["qg-size"],
                    "with tune `grain`, unless adaptive_quantization is `spatial` or `cutree` is `1`",
                )
            }
            "libsvtav1"
                if preset
                    .and_then(|preset| preset.parse::<u8>().ok())
                    .is_some_and(|preset| preset >= 9) =>
            {
                (&["fast-decode"], "with a preset above `8`")
            }
            "hevc_nvenc" if tuning.b_frames == Some(0) => (&["b_ref_mode"], "with b_frames `0`"),
            "hevc_nvenc"
                if tuning.b_frames.is_none()
                    && (preset == Some("p1") || matches!(tune, Some("ll" | "ull"))) =>
            {
                (
                    &["b_ref_mode"],
                    "with preset `p1` or tune `ll` or `ull`, unless b_frames is set",
                )
            }
            _ => return Ok(()),
        };
        match names.iter().find(|name| self.get(name).is_some()) {
            Some(name) => Err(format!("encoder option `{name}` does nothing {reason}")),
            None => Ok(()),
        }
    }

    fn validate_needs(&self, option: &EncoderOption) -> Result<(), String> {
        let Some((other, allowed)) = option.needs else {
            return Ok(());
        };
        let value = self.get(other);
        let (met, wanted) = if allowed.is_empty() {
            (
                value.is_some_and(|value| value != "0"),
                "above 0".to_owned(),
            )
        } else {
            (
                value.is_some_and(|value| allowed.contains(&value)),
                quoted(allowed),
            )
        };
        if met {
            return Ok(());
        }
        Err(format!(
            "encoder option `{}` does nothing unless `{other}` is also set to {wanted}",
            option.name
        ))
    }
}

fn refusal(encoder: &str, name: &str, offered: &[EncoderOption]) -> String {
    if offered.is_empty() {
        return format!("`{encoder}` has no encoder_options");
    }
    let plain = name.to_ascii_lowercase().replace('_', "-");
    if let Some((setting, _)) = NAMED_SETTINGS
        .iter()
        .find(|(_, names)| names.contains(&plain.as_str()))
    {
        return format!("encoder option `{name}` is controlled by the setting `{setting}`");
    }
    if FILE_OPTIONS.contains(&plain.as_str()) {
        return format!("encoder option `{name}` reads or writes files, which a policy may not do");
    }
    let names: Vec<&str> = offered.iter().map(|option| option.name).collect();
    format!(
        "`{encoder}` has no encoder option `{name}` that VOOM offers; it has {}",
        quoted(&names)
    )
}

fn quoted(words: &[&str]) -> String {
    let words: Vec<String> = words.iter().map(|word| format!("`{word}`")).collect();
    words.join(", ")
}

#[cfg(test)]
#[path = "encoder_options_test.rs"]
mod tests;
