//! Takes the same picture out of a converted file and its original (ADR 0189).

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::operations::score_quality::PictureChanges;

/// Two such pictures and their frame fit into the 64 KiB of a result.
pub const MOST_PICTURE_BYTES: usize = 22 * 1024;

/// The worker only reads the files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakePicturesRequest {
    pub converted_path: String,
    pub original_path: String,
    pub changes: PictureChanges,
    pub at_ms: u64,
}

/// Both pictures have the same size in pixels and were compressed in the same way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakePicturesResult {
    pub original: JpegPicture,
    pub converted: JpegPicture,
}

/// A JPEG file of at most [`MOST_PICTURE_BYTES`], as base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct JpegPicture(String);

impl JpegPicture {
    /// # Errors
    /// Returns what is wrong with the file.
    pub fn new(file: &[u8]) -> Result<Self, String> {
        if file.len() > MOST_PICTURE_BYTES {
            return Err(format!(
                "a picture has {} bytes, and {MOST_PICTURE_BYTES} are allowed",
                file.len()
            ));
        }
        if !file.starts_with(&[0xff, 0xd8, 0xff]) {
            return Err("a picture is no JPEG file".to_owned());
        }
        Ok(Self(STANDARD.encode(file)))
    }

    #[must_use]
    pub fn base64(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for JpegPicture {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let file = STANDARD
            .decode(&text)
            .map_err(|error| format!("a picture is no base64: {error}"))?;
        Self::new(&file)
    }
}

impl From<JpegPicture> for String {
    fn from(picture: JpegPicture) -> Self {
        picture.0
    }
}

#[cfg(test)]
#[path = "take_pictures_test.rs"]
mod tests;
