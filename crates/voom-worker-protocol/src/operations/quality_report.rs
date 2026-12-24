//! What a video step measured for its quality target (ADR 0176).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Starts the name of the folder in which a video step keeps its samples and unfinished encodes.
/// The folder is inside the staging folder of the step.
pub const QUALITY_FOLDER_PREFIX: &str = "voom-quality-";

/// A quality score in hundredths, so that what is recorded is what was compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Score(pub u32);

impl fmt::Display for Score {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}", self.0 / 100, self.0 % 100)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityReport {
    /// What the encoder calls its quality setting, such as `crf`.
    pub setting_name: String,
    /// The model behind a VMAF score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absent when each try used the whole video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<QualitySamples>,
    pub tries: Vec<QualityTry>,
    /// The encodes of the whole file. The last one was published if the step made a new file.
    pub encodes: Vec<QualityEncode>,
}

impl QualityReport {
    /// The search and the finished files in one sentence.
    #[must_use]
    pub fn summary(&self, original_bytes: u64) -> String {
        let percent = |bytes: u64| {
            let tenths = u128::from(bytes) * 1000 / u128::from(original_bytes.max(1));
            format!("{}.{} %", tenths / 10, tenths % 10)
        };
        let tries: Vec<String> = self
            .tries
            .iter()
            .map(|tried| format!("{}: {}", tried.setting, tried.average))
            .collect();
        let encodes = self.encodes.iter().map(|encode| {
            let scores = encode.scores.map_or_else(String::new, |scores| {
                format!("{}, worst scenes {}, ", scores.average, scores.worst_scenes)
            });
            format!(
                "whole file with {} {}: {scores}{} of the original size",
                self.setting_name,
                encode.setting,
                percent(encode.size_bytes)
            )
        });
        let mut parts = vec![format!("tried {} {}", self.setting_name, tries.join(", "))];
        parts.extend(encodes);
        parts.join("; ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualitySamples {
    pub length_ms: u64,
    pub positions_ms: Vec<u64>,
}

/// One setting of the encoder, tried on the samples.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityTry {
    pub setting: u8,
    pub average: Score,
    /// Size of the whole new file with this setting, with its other tracks.
    pub estimated_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityEncode {
    pub setting: u8,
    /// The end of the path this encode wrote to. The worker renames the accepted file.
    pub written_as: String,
    pub size_bytes: u64,
    /// Absent when the size already decided against this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scores: Option<QualityScores>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityScores {
    /// Mean of all frames.
    pub average: Score,
    /// Of all 4-second scenes, 95 % have this score or a better one.
    pub worst_scenes: Score,
}

#[cfg(test)]
#[path = "quality_report_test.rs"]
mod tests;
