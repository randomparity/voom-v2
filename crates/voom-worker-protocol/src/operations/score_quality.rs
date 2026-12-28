//! Scores a converted file against its original (ADR 0189).
//!
//! A scorer is part of a worker. The worker lists its scorers when it starts, so nothing else has to
//! know what they measure.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::operations::verify_artifact::VerifyArtifactExpectedFacts;

/// The names without a prefix. All other scorers need one, such as `acme.faces`.
const BUILT_IN: [&str; 3] = ["vmaf", "banding", "xpsnr"];
const MOST_LISTED_BYTES: usize = 8 * 1024;
const LONGEST_NAME: usize = 64;
const MOST_SCENES: usize = 20;
const LONGEST_REASON: usize = 4 * 1024;

/// A scorer of a worker, as the worker describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScorerDescription {
    pub name: String,
    /// Changes when the same files can get other values.
    pub version: String,
    pub measures: Vec<MeasureDescription>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureDescription {
    pub name: String,
    pub better: Better,
    /// The lowest and highest possible value, in whole units.
    pub min: i32,
    pub max: i32,
    pub meaning: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Better {
    Lower,
    Higher,
}

impl ScorerDescription {
    /// Checks what a worker lists when it starts.
    ///
    /// # Errors
    /// Returns a description of the first problem.
    pub fn check_list(scorers: &[Self]) -> Result<(), String> {
        let bytes = serde_json::to_vec(scorers).map_err(|error| error.to_string())?;
        if bytes.len() > MOST_LISTED_BYTES {
            return Err(format!(
                "it has {} bytes, but {MOST_LISTED_BYTES} are allowed",
                bytes.len()
            ));
        }
        let mut names = BTreeSet::new();
        for scorer in scorers {
            scorer.check()?;
            if !names.insert(&scorer.name) {
                return Err(format!("scorer `{}` is listed twice", scorer.name));
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), String> {
        let name = &self.name;
        if name.len() > LONGEST_NAME || !name.split('.').all(is_word) {
            return Err(format!("`{name}` is not a name for a scorer"));
        }
        if !name.contains('.') && !BUILT_IN.contains(&name.as_str()) {
            return Err(format!(
                "scorer `{name}` needs a prefix, such as `acme.{name}`"
            ));
        }
        if !is_line(&self.version) {
            return Err(format!("scorer `{name}` has no usable version"));
        }
        if self.measures.is_empty() {
            return Err(format!("scorer `{name}` has no measures"));
        }
        let mut measures = BTreeSet::new();
        for measure in &self.measures {
            let measured = format!("{name}.{}", measure.name);
            if measure.name.len() > LONGEST_NAME || !is_word(&measure.name) {
                return Err(format!("`{measured}` is not a name for a measure"));
            }
            if !measures.insert(&measure.name) {
                return Err(format!("measure `{measured}` is listed twice"));
            }
            if measure.min >= measure.max {
                return Err(format!("measure `{measured}` has no range"));
            }
            if !is_line(&measure.meaning) {
                return Err(format!("measure `{measured}` does not say what it means"));
            }
        }
        Ok(())
    }
}

fn is_word(text: &str) -> bool {
    text.starts_with(|first: char| first.is_ascii_lowercase())
        && text
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn is_line(text: &str) -> bool {
    !text.trim().is_empty() && !text.contains(char::is_control)
}

/// What the conversion did to the picture on purpose. A scorer does the same to the original before
/// it compares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PictureChanges {
    pub deinterlaced: bool,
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

/// A value in hundredths, so that what is recorded is what was compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Hundredths(pub i64);

impl fmt::Display for Hundredths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let value = self.0.unsigned_abs();
        write!(f, "{sign}{}.{:02}", value / 100, value % 100)
    }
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
        scorer.check_result(scores)?;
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

impl ScorerDescription {
    fn check_result(&self, scores: &ScorerResult) -> Result<(), String> {
        let name = &self.name;
        if scores.version != self.version {
            return Err(format!(
                "scorer `{name}` started with version `{}`, but its result has version `{}`",
                self.version, scores.version
            ));
        }
        for measure in &self.measures {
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
        let listed = |wanted: &str| self.measures.iter().find(|m| m.name == wanted);
        if let Some(unknown) = scores.values.keys().find(|key| listed(key).is_none()) {
            return Err(format!(
                "`{name}.{unknown}` is not a measure of this scorer"
            ));
        }
        for scene in &scores.weakest_scenes {
            let measure = listed(&scene.measure).ok_or_else(|| {
                format!("a scene has the unknown measure `{name}.{}`", scene.measure)
            })?;
            measure.check_value(name, scene.value)?;
            if scene.length_ms == 0 || scene.start_ms.checked_add(scene.length_ms).is_none() {
                return Err(format!(
                    "`{name}.{}` has a scene without length",
                    measure.name
                ));
            }
        }
        Ok(())
    }
}

impl MeasureDescription {
    fn check_value(&self, scorer: &str, value: Hundredths) -> Result<(), String> {
        let range = i64::from(self.min) * 100..=i64::from(self.max) * 100;
        if range.contains(&value.0) {
            return Ok(());
        }
        Err(format!(
            "`{scorer}.{}` is {value}, which is not between {} and {}",
            self.name, self.min, self.max
        ))
    }
}

#[cfg(test)]
#[path = "score_quality_test.rs"]
mod tests;
