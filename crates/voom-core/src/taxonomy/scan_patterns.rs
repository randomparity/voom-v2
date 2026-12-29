//! Which files of a storage root belong to the library (ADR 0190).

use serde::{Deserialize, Serialize};

use crate::VoomError;

/// The include and exclude patterns of a storage root, matched against paths below that root.
///
/// `*` stands for any part of a name, `?` for one character, and `**` as a whole part of a path for
/// any number of folders, also none. A pattern without `/` matches a name at any depth. Letters
/// match in the same case only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanPatterns {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

impl ScanPatterns {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// # Errors
    /// Returns [`VoomError::Config`] for a pattern that no path below a root can match.
    pub fn validate(&self) -> Result<(), VoomError> {
        self.include
            .iter()
            .chain(&self.exclude)
            .try_for_each(|pattern| validate_scan_pattern(pattern))
    }

    /// Whether an exclude pattern matches this file or folder, or a folder above it.
    #[must_use]
    pub fn excludes(&self, path: &str) -> bool {
        matches_any(&self.exclude, path)
    }

    /// Whether this main file belongs to the library. An include pattern that matches a folder
    /// includes everything below it. Without include patterns every file is included.
    #[must_use]
    pub fn selects(&self, path: &str) -> bool {
        (self.include.is_empty() || matches_any(&self.include, path)) && !self.excludes(path)
    }
}

/// # Errors
/// Returns [`VoomError::Config`] for a pattern that no path below a root can match.
pub fn validate_scan_pattern(pattern: &str) -> Result<(), VoomError> {
    let is_usable = |part: &str| !matches!(part, "" | "." | "..") && !part.contains('\0');
    if pattern.split('/').all(is_usable) {
        return Ok(());
    }
    Err(VoomError::Config(format!(
        "scan pattern {pattern:?} can match nothing: write it relative to the root, without a `/` at \
         either end and without empty, `.` or `..` parts"
    )))
}

fn matches_any(patterns: &[String], path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    patterns.iter().any(|pattern| {
        if !pattern.contains('/') {
            return parts.iter().any(|part| matches_name(pattern, part));
        }
        let pattern: Vec<&str> = pattern.split('/').collect();
        (1..=parts.len()).any(|end| {
            wildcard(
                &pattern,
                &parts[..end],
                |part| *part == "**",
                |pattern, part| matches_name(pattern, part),
            )
        })
    })
}

fn matches_name(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    wildcard(
        &pattern,
        &name,
        |sign| *sign == '*',
        |sign, letter| *sign == '?' || sign == letter,
    )
}

/// Matches all of `text`. A wildcard first takes nothing and then one more item each time the rest
/// does not fit; only the last wildcard has to be tried again, so no pattern is slow.
fn wildcard<P, T>(
    pattern: &[P],
    text: &[T],
    is_any: impl Fn(&P) -> bool,
    fits: impl Fn(&P, &T) -> bool,
) -> bool {
    let (mut at, mut read) = (0, 0);
    let mut last_any = None;
    while read < text.len() {
        if pattern.get(at).is_some_and(&is_any) {
            last_any = Some((at, read));
            at += 1;
        } else if pattern.get(at).is_some_and(|sign| fits(sign, &text[read])) {
            at += 1;
            read += 1;
        } else if let Some((any, taken)) = last_any {
            last_any = Some((any, taken + 1));
            at = any + 1;
            read = taken + 1;
        } else {
            return false;
        }
    }
    pattern[at..].iter().all(is_any)
}

#[cfg(test)]
#[path = "scan_patterns_test.rs"]
mod tests;
