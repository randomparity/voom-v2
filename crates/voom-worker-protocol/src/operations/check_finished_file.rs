use serde::{Deserialize, Serialize};

use crate::operations::verify_artifact::VerifyArtifactExpectedFacts;

/// Reads a finished file and its original to their ends and compares them (ADR 0183).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckFinishedFileRequest {
    pub finished_path: String,
    pub original_path: String,
    pub original_expected: VerifyArtifactExpectedFacts,
    /// The finished file has the pictures of the film, fewer than the original (ADR 0191).
    pub film_rebuilt: bool,
}

/// The finished file passes when there are no `problems`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckFinishedFileResult {
    pub problems: Vec<String>,
    /// Absent when the original is not the file that was scanned.
    pub original: Option<FileContent>,
    /// Absent when the original already had a problem, because the check then stops.
    pub finished: Option<FileContent>,
}

/// What was found in a file by reading it to its end.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileContent {
    /// The time at which the content ends by the file's header.
    pub stated_ms: Option<i64>,
    /// How many error messages `FFmpeg` wrote, and the first of them.
    pub errors: u64,
    pub first_error: Option<String>,
    pub streams: Vec<StreamContent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamContent {
    pub kind: StreamKind,
    /// Decoded frames, or packets of an original whose video was not decoded.
    pub frames: u64,
    pub start_ms: i64,
    pub end_ms: i64,
    /// How long a decoded audio track has nothing between its frames, in pauses of more than 50 ms.
    /// It is 0 for an original whose audio was not decoded.
    pub pauses_ms: i64,
    /// The start and end of each of these pauses, in milliseconds. Only the check itself needs them,
    /// so they are not part of the message.
    #[serde(skip)]
    pub pauses: Vec<(i64, i64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
}
