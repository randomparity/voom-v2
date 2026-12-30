//! Scores a converted file against its original (ADR 0189).
//!
//! A scorer is part of a worker. The worker lists its scorers when it starts, so nothing else has to
//! know what they measure.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use voom_core::DeinterlaceMode;
pub use voom_core::quality_score::{Better, Hundredths, MeasureDescription, ScorerDescription};

use crate::operations::verify_artifact::VerifyArtifactExpectedFacts;

const MOST_SCENES: usize = 20;
const LONGEST_REASON: usize = 4 * 1024;

/// What the conversion did to the picture on purpose. A scorer does the same to the original before
/// it compares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PictureChanges {
    /// Never `film` for an original that was not rebuilt (ADR 0191), nor `auto` for one that was
    /// left alone.
    pub deinterlace: DeinterlaceMode,
    /// Absent when the size is that of the original.
    pub new_size: Option<PictureSize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PictureSize {
    pub width: u32,
    pub height: u32,
}

/// The worker only reads the files. The node agent compares both with their expected size and hash
/// before and after the work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreQualityRequest {
    pub converted_path: String,
    pub converted_expected: VerifyArtifactExpectedFacts,
    pub original_path: String,
    pub original_expected: VerifyArtifactExpectedFacts,
    /// Each of them is one that the worker listed.
    pub scorers: Vec<String>,
    pub changes: PictureChanges,
}

/// Each scorer of the request has one entry, in one of the two lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreQualityResult {
    pub scores: Vec<ScorerResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_scored: Vec<ScorerFailure>,
}

/// A scorer that could not score the files, while others of the same worker perhaps could.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScorerFailure {
    pub scorer: String,
    /// At most 4 KiB.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScorerResult {
    pub scorer: String,
    pub version: String,
    /// One value for each measure of the scorer.
    pub values: BTreeMap<String, Hundredths>,
    /// At most 20 for each measure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weakest_scenes: Vec<WeakScene>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeakScene {
    pub measure: String,
    pub start_ms: u64,
    pub length_ms: u64,
    pub value: Hundredths,
}

/// Compares a result with what was wanted and with what the worker listed when it started.
///
/// # Errors
/// Returns a description of the first difference.
pub fn check_scores(
    result: &ScoreQualityResult,
    wanted: &[String],
    offered: &[ScorerDescription],
) -> Result<(), String> {
    let scored = result.scores.iter().map(|s| s.scorer.as_str());
    let not_scored = result.not_scored.iter().map(|s| s.scorer.as_str());
    let named: Vec<&str> = scored.chain(not_scored).collect();
    let found: BTreeSet<&str> = named.iter().copied().collect();
    let expected: BTreeSet<&str> = wanted.iter().map(String::as_str).collect();
    if found != expected || named.len() != expected.len() {
        return Err(format!(
            "scores of `{}` were wanted, but the worker returned `{}`",
            wanted.join("`, `"),
            named.join("`, `")
        ));
    }
    for scores in &result.scores {
        let scorer = offered
            .iter()
            .find(|scorer| scorer.name == scores.scorer)
            .ok_or_else(|| format!("the worker did not list scorer `{}`", scores.scorer))?;
        check_result(scorer, scores)?;
    }
    for failure in &result.not_scored {
        if failure.reason.trim().is_empty() || failure.reason.len() > LONGEST_REASON {
            return Err(format!(
                "scorer `{}` failed without a reason of at most {LONGEST_REASON} bytes",
                failure.scorer
            ));
        }
    }
    Ok(())
}

fn check_result(listed: &ScorerDescription, scores: &ScorerResult) -> Result<(), String> {
    let name = &listed.name;
    if scores.version != listed.version {
        return Err(format!(
            "scorer `{name}` started with version `{}`, but its result has version `{}`",
            listed.version, scores.version
        ));
    }
    for measure in &listed.measures {
        let value = scores
            .values
            .get(&measure.name)
            .ok_or_else(|| format!("`{name}.{}` is missing", measure.name))?;
        measure.check_value(name, *value)?;
        let scenes = scores
            .weakest_scenes
            .iter()
            .filter(|scene| scene.measure == measure.name);
        if scenes.count() > MOST_SCENES {
            return Err(format!(
                "`{name}.{}` has more than {MOST_SCENES} scenes",
                measure.name
            ));
        }
    }
    let measure = |wanted: &str| listed.measures.iter().find(|m| m.name == wanted);
    if let Some(unknown) = scores.values.keys().find(|key| measure(key).is_none()) {
        return Err(format!(
            "`{name}.{unknown}` is not a measure of this scorer"
        ));
    }
    for scene in &scores.weakest_scenes {
        let measure = measure(&scene.measure)
            .ok_or_else(|| format!("a scene has the unknown measure `{name}.{}`", scene.measure))?;
        measure.check_value(name, scene.value)?;
        let problem = if scene.length_ms == 0 {
            "without length"
        } else if i64::try_from(scene.start_ms.saturating_add(scene.length_ms)).is_err() {
            "at an impossible time"
        } else {
            continue;
        };
        return Err(format!("`{name}.{}` has a scene {problem}", measure.name));
    }
    Ok(())
}

#[cfg(test)]
#[path = "score_quality_test.rs"]
mod tests;
