//! A wanted quality that is measured per file, instead of one encoder number for all files (ADR 0176).

use serde::{Deserialize, Serialize};

use crate::encoder_caps::{EncoderDescriptor, QualityDomain};
use crate::encoder_options::EncoderOptions;

/// The size limit of a policy that states a target but no limit, in percent.
pub const DEFAULT_TARGET_MAX_SIZE_PERCENT: u32 = 100;

/// How the difference between a new video and its source is measured.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum QualityMetric {
    #[default]
    Vmaf,
    Xpsnr,
}

impl QualityMetric {
    pub const ALL: [Self; 2] = [Self::Vmaf, Self::Xpsnr];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vmaf => "vmaf",
            Self::Xpsnr => "xpsnr",
        }
    }

    /// The highest score that can be asked for.
    const fn highest(self) -> u8 {
        match self {
            Self::Vmaf => 100,
            Self::Xpsnr => 60,
        }
    }

    /// # Errors
    /// Returns a descriptive error for an unknown name.
    pub fn parse(value: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|metric| metric.as_str() == value)
            .ok_or_else(|| format!("metric `{value}` must be vmaf or xpsnr"))
    }
}

/// What gives way when the target and the size limit cannot both be met.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnConflict {
    #[default]
    KeepOriginal,
    FavorQuality,
    FavorSize,
}

impl OnConflict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::KeepOriginal => "keep_original",
            Self::FavorQuality => "favor_quality",
            Self::FavorSize => "favor_size",
        }
    }

    /// # Errors
    /// Returns a descriptive error for an unknown name.
    pub fn parse(value: &str) -> Result<Self, String> {
        [Self::KeepOriginal, Self::FavorQuality, Self::FavorSize]
            .into_iter()
            .find(|choice| choice.as_str() == value)
            .ok_or_else(|| {
                format!("on_conflict `{value}` must be keep_original, favor_quality or favor_size")
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityTarget {
    pub metric: QualityMetric,
    /// Average score of all frames.
    pub average: u8,
    /// Score that 95 % of all 4-second scenes must reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_scenes: Option<u8>,
    pub on_conflict: OnConflict,
}

impl QualityTarget {
    pub const KEYS: [&'static str; 3] = ["metric", "average", "worst_scenes"];

    /// Reads a target from the values of its settings.
    ///
    /// # Errors
    /// Returns a descriptive error when `average` is missing or a value is not allowed.
    pub fn from_text(
        get: impl Fn(&str) -> Option<String>,
        on_conflict: OnConflict,
    ) -> Result<Self, String> {
        let metric = get("metric")
            .map(|value| QualityMetric::parse(&value))
            .transpose()?
            .unwrap_or_default();
        let score = |name: &str| {
            get(name)
                .map(|value| {
                    value
                        .parse::<u8>()
                        .map_err(|_| format!("{name} `{value}` must be a whole number"))
                })
                .transpose()
        };
        let target = Self {
            metric,
            average: score("average")?.ok_or("quality_target needs `average`")?,
            worst_scenes: score("worst_scenes")?,
            on_conflict,
        };
        target.validate_scores()?;
        Ok(target)
    }

    fn validate_scores(self) -> Result<(), String> {
        let highest = self.metric.highest();
        let scores = [Some(self.average), self.worst_scenes];
        if scores
            .into_iter()
            .flatten()
            .any(|score| !(1..=highest).contains(&score))
        {
            return Err(format!(
                "scores of {} must be from 1 to {highest}",
                self.metric.as_str()
            ));
        }
        if self.worst_scenes.is_some_and(|worst| worst > self.average) {
            return Err("worst_scenes must not be above average".to_owned());
        }
        Ok(())
    }

    /// Checks the target against the other settings of its profile.
    ///
    /// # Errors
    /// Returns a descriptive error when the settings cannot work together.
    pub fn validate(
        self,
        descriptor: &EncoderDescriptor,
        max_size_percent: Option<u32>,
        tune: Option<&str>,
        options: &EncoderOptions,
    ) -> Result<(), String> {
        self.validate_scores()?;
        let encoder = descriptor.encoder;
        if matches!(descriptor.quality_domain, QualityDomain::BitrateKbps { .. }) {
            return Err(format!(
                "`{encoder}` is set by bitrate and cannot follow a quality_target"
            ));
        }
        if tune == Some("lossless") {
            return Err("tune `lossless` cannot follow a quality_target".to_owned());
        }
        // The value 0 adds no grain.
        if let Some(name) = ["film-grain", "denoise-noise-level"]
            .into_iter()
            .find(|name| options.get(name).is_some_and(|value| value != "0"))
        {
            return Err(format!(
                "encoder option `{name}` adds grain, which spoils the score of a quality_target"
            ));
        }
        if self.on_conflict == OnConflict::FavorSize && max_size_percent.is_none() {
            return Err("on_conflict favor_size needs a max_size_percent".to_owned());
        }
        Ok(())
    }

    /// The parts of a profile's identity.
    #[must_use]
    pub fn parts(self) -> Vec<String> {
        let mut parts = vec![
            format!("metric={}", self.metric.as_str()),
            format!("average={}", self.average),
        ];
        if let Some(worst) = self.worst_scenes {
            parts.push(format!("worst_scenes={worst}"));
        }
        parts.push(format!("on_conflict={}", self.on_conflict.as_str()));
        parts
    }
}

/// A named set of values for a [`QualityTarget`] and its size limit (ADR 0177).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityGoal {
    Archive,
    Balanced,
    Compact,
}

/// The values of a [`QualityGoal`], measured with VMAF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityGoalValues {
    pub average: u8,
    pub worst_scenes: u8,
    pub max_size_percent: u32,
}

impl QualityGoal {
    /// # Errors
    /// Returns a descriptive error for an unknown name.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "archive" => Ok(Self::Archive),
            "balanced" => Ok(Self::Balanced),
            "compact" => Ok(Self::Compact),
            _ => Err(format!(
                "goal `{value}` must be archive, balanced or compact"
            )),
        }
    }

    #[must_use]
    pub const fn values(self) -> QualityGoalValues {
        let (average, worst_scenes, max_size_percent) = match self {
            Self::Archive => (96, 92, 90),
            Self::Balanced => (94, 88, 80),
            Self::Compact => (91, 84, 70),
        };
        QualityGoalValues {
            average,
            worst_scenes,
            max_size_percent,
        }
    }
}

#[cfg(test)]
#[path = "quality_target_test.rs"]
mod tests;
