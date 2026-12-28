//! What scorers measure in a converted file, and the limits that a user sets for it (ADR 0189).

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

const MOST_LISTED_BYTES: usize = 8 * 1024;
const LONGEST_NAME: usize = 64;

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
        check_scorer_name(name)?;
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

/// # Errors
/// Returns why no scorer can have this name.
pub fn check_scorer_name(name: &str) -> Result<(), String> {
    if name.len() > LONGEST_NAME || !name.split('.').all(is_word) {
        return Err(format!("`{name}` is not a name for a scorer"));
    }
    if name.contains('.') || BuiltInScorer::parse(name).is_some() {
        return Ok(());
    }
    let built_in = BuiltInScorer::ALL.map(BuiltInScorer::name);
    Err(format!(
        "scorer `{name}` needs a prefix, such as `acme.{name}`; only {} have none",
        built_in.join(", ")
    ))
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

impl MeasureDescription {
    /// # Errors
    /// Returns a description of a value outside the range of this measure.
    pub fn check_value(&self, scorer: &str, value: Hundredths) -> Result<(), String> {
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

/// A value in hundredths, so that what is recorded is what was compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Hundredths(pub i64);

impl Hundredths {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a value is within a range of 32-bit numbers"
    )]
    #[must_use]
    pub fn decimal(self) -> f64 {
        self.0 as f64 / 100.0
    }
}

impl fmt::Display for Hundredths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let value = self.0.unsigned_abs();
        write!(f, "{sign}{}.{:02}", value / 100, value % 100)
    }
}

/// The scorers without a prefix in their name. All others need one, such as `acme.faces`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BuiltInScorer {
    Vmaf,
    Banding,
    Xpsnr,
}

impl BuiltInScorer {
    pub const ALL: [Self; 3] = [Self::Vmaf, Self::Banding, Self::Xpsnr];

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scorer| scorer.name() == name)
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Vmaf => "vmaf",
            Self::Banding => "banding",
            Self::Xpsnr => "xpsnr",
        }
    }

    /// Changes when the same files can get other values.
    #[must_use]
    pub const fn version(self) -> &'static str {
        match self {
            Self::Vmaf => "0.6.1",
            Self::Banding | Self::Xpsnr => "1",
        }
    }

    #[must_use]
    pub fn description(self) -> ScorerDescription {
        let measure = |name: &str, better, min, max, meaning: &str| MeasureDescription {
            name: name.to_owned(),
            better,
            min,
            max,
            meaning: meaning.to_owned(),
        };
        let measures = match self {
            Self::Vmaf => vec![
                measure(
                    "average",
                    Better::Higher,
                    0,
                    100,
                    "how alike both videos look, over the whole video; 100 is no visible difference",
                ),
                measure(
                    "worst_scenes",
                    Better::Higher,
                    0,
                    100,
                    "95 of 100 scenes of 4 seconds score at least this much",
                ),
            ],
            Self::Banding => vec![
                measure(
                    "new",
                    Better::Lower,
                    0,
                    24,
                    "visible steps in smooth areas of the converted file; about 5 is slightly \
                     annoying",
                ),
                measure(
                    "original",
                    Better::Lower,
                    0,
                    24,
                    "visible steps in smooth areas of the original",
                ),
                measure(
                    "added",
                    Better::Lower,
                    -24,
                    24,
                    "banding of the converted file less that of the original",
                ),
            ],
            Self::Xpsnr => vec![
                measure(
                    "average",
                    Better::Higher,
                    0,
                    60,
                    "how small the differences between the pixels are, in decibels, over the whole \
                     video",
                ),
                measure(
                    "worst_scenes",
                    Better::Higher,
                    0,
                    60,
                    "95 of 100 scenes of 4 seconds have at least this many decibels",
                ),
            ],
        };
        ScorerDescription {
            name: self.name().to_owned(),
            version: self.version().to_owned(),
            measures,
        }
    }
}

/// A limit such as `banding.added <= 2`.
// payload-contract: exempt — Deserialize delegates to the parser of a policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct QualityLimit {
    pub scorer: String,
    pub measure: String,
    /// Whether the value must be at least `value`, or at most.
    pub at_least: bool,
    pub value: Hundredths,
}

impl FromStr for QualityLimit {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wrong = || {
            format!("`{text}` is not a limit such as `vmaf.average >= 93` or `banding.added <= 2`")
        };
        let (measure, at_least, value) = match (text.split_once(">="), text.split_once("<=")) {
            (Some((measure, value)), None) => (measure, true, value),
            (None, Some((measure, value))) => (measure, false, value),
            _ => return Err(wrong()),
        };
        // The name of a scorer can have dots.
        let (scorer, measure) = measure.trim().rsplit_once('.').ok_or_else(wrong)?;
        if scorer.is_empty() || measure.is_empty() || measure.contains(char::is_whitespace) {
            return Err(wrong());
        }
        Ok(Self {
            scorer: scorer.to_owned(),
            measure: measure.to_owned(),
            at_least,
            value: hundredths(value.trim()).ok_or_else(wrong)?,
        })
    }
}

/// A decimal number with two places at most.
fn hundredths(text: &str) -> Option<Hundredths> {
    let (sign, digits) = text.strip_prefix('-').map_or((1, text), |rest| (-1, rest));
    let (whole, part) = digits.split_once('.').unwrap_or((digits, "0"));
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if !is_number(whole) || !is_number(part) || part.len() > 2 {
        return None;
    }
    let part: i64 = format!("{part:0<2}").parse().ok()?;
    let whole: i64 = whole.parse().ok()?;
    Some(Hundredths(
        sign * whole.checked_mul(100)?.checked_add(part)?,
    ))
}

impl TryFrom<String> for QualityLimit {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<QualityLimit> for String {
    fn from(limit: QualityLimit) -> Self {
        limit.to_string()
    }
}

impl fmt::Display for QualityLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.at_least { ">=" } else { "<=" };
        let value = self.value.to_string();
        let value = value.trim_end_matches('0').trim_end_matches('.');
        write!(f, "{}.{} {sign} {value}", self.scorer, self.measure)
    }
}

impl QualityLimit {
    /// Checks that a file can keep this limit, and miss it.
    ///
    /// # Errors
    /// Returns what does not fit the scorer.
    pub fn check(&self, scorer: &ScorerDescription) -> Result<(), String> {
        let name = &self.scorer;
        let measures = &scorer.measures;
        let Some(measure) = measures.iter().find(|m| m.name == self.measure) else {
            let known: Vec<_> = measures.iter().map(|m| m.name.as_str()).collect();
            return Err(format!(
                "scorer `{name}` has no measure `{}`; it has: {}",
                self.measure,
                known.join(", ")
            ));
        };
        let (sign, better) = match measure.better {
            Better::Higher => (">=", "higher"),
            Better::Lower => ("<=", "lower"),
        };
        if self.at_least != (measure.better == Better::Higher) {
            return Err(format!(
                "`{name}.{}` needs `{sign}`, because a {better} value is better",
                measure.name
            ));
        }
        measure.check_value(name, self.value)
    }
}

/// What the limits of a check say about a file, or about one scorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityVerdict {
    /// All limits are met.
    Passed,
    /// A limit is missed.
    Low,
    /// A scorer with a limit gave no valid result.
    NotScored,
}

impl QualityVerdict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Low => "low",
            Self::NotScored => "not_scored",
        }
    }
}

impl FromStr for QualityVerdict {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        [Self::Passed, Self::Low, Self::NotScored]
            .into_iter()
            .find(|verdict| verdict.as_str() == text)
            .ok_or_else(|| format!("`{text}` is not a verdict; they are passed, low, not_scored"))
    }
}

#[cfg(test)]
#[path = "quality_score_test.rs"]
mod tests;
