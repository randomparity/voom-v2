//! Pure scan classification logic, relocated from the control plane's
//! transitional discovery module (`voom-control-plane/src/scan/discovery.rs`)
//! per ADR 0077 / spec C3: extension tables, sidecar kinds and roles,
//! allowlist filtering, and longest-stem sidecar-to-primary matching.
//!
//! Filesystem walking lives in [`crate::walk`]; everything here is pure so
//! tests exercise classification without touching the filesystem.

use std::cmp::Reverse;
use std::path::Path;

/// Media extensions scanned by default. An empty request allowlist means
/// "use these defaults" rather than "scan nothing".
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "avi", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "ts", "webm",
];

/// Image extensions classified as poster sidecars.
pub const SUPPORTED_IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "tbn"];

/// Kind of external sidecar asset a discovered file maps to. Maps to a
/// `voom_store` `BundleMemberRole` in `scan::persist`. See ADR 0022.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarKind {
    Subtitle,
    /// What `extract audio` delivers.
    Audio,
    Nfo,
    Poster,
    Trailer,
}

impl SidecarKind {
    /// Wire `kind` string carried on a sidecar `ScanCandidateFile`.
    #[must_use]
    pub const fn role(self) -> &'static str {
        match self {
            Self::Subtitle => "external_subtitle",
            Self::Audio => "external_audio",
            Self::Nfo => "nfo",
            Self::Poster => "poster",
            Self::Trailer => "trailer",
        }
    }
}

#[must_use]
pub fn is_supported_media_path(path: &Path) -> bool {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| {
            SUPPORTED_EXTENSIONS
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
}

/// True when `path` is primary media under the given extension allowlist. An
/// **empty** allowlist means "use the built-in `SUPPORTED_EXTENSIONS`" — so a
/// root that configures no allowlist scans the default media set. A non-empty
/// allowlist restricts primary-media discovery to those extensions
/// (case-insensitive). Sidecar classification is unaffected.
#[must_use]
pub fn matches_media_extension(path: &Path, allowlist: &[String]) -> bool {
    if allowlist.is_empty() {
        return is_supported_media_path(path);
    }
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| {
            allowlist
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

/// Classify a file as an external sidecar asset by extension and, for
/// trailers, filename convention. Returns `None` for primary media and for
/// anything outside the V1 sidecar set. See ADR 0022.
#[must_use]
pub fn classify_sidecar(path: &Path) -> Option<SidecarKind> {
    let ext = path.extension().and_then(std::ffi::OsStr::to_str)?;
    if ext.eq_ignore_ascii_case("srt") || ext.eq_ignore_ascii_case("ass") {
        return Some(SidecarKind::Subtitle);
    }
    if ext.eq_ignore_ascii_case("ogg") {
        return Some(SidecarKind::Audio);
    }
    if ext.eq_ignore_ascii_case("nfo") {
        return Some(SidecarKind::Nfo);
    }
    if SUPPORTED_IMAGE_EXTENSIONS
        .iter()
        .any(|supported| ext.eq_ignore_ascii_case(supported))
    {
        return Some(SidecarKind::Poster);
    }
    if is_supported_media_path(path) && has_trailer_suffix(path) {
        return Some(SidecarKind::Trailer);
    }
    None
}

fn has_trailer_suffix(path: &Path) -> bool {
    path.file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|stem| {
            let stem = stem.to_ascii_lowercase();
            stem.ends_with("-trailer") || stem.ends_with(".trailer")
        })
}

/// Index of the primary candidate whose stem best matches `sidecar`. A match in
/// the folder of the sidecar wins over one in another folder. Then the longest
/// stem wins, so an exact match wins over a prefix match; among matches of equal
/// stem length the lexicographically smallest candidate locator wins, keeping
/// grouping deterministic.
///
/// `candidates` are primary locators in discovery order; returned indexes
/// align with the caller's candidate list.
///
/// A sidecar whose stem prefixes no accepted primary (for example
/// `movie2.srt` beside only `movie.mkv`) yields `None` and degrades to a
/// counted skip upstream.
#[must_use]
pub fn best_sidecar_candidate(candidates: &[String], sidecar: &str) -> Option<usize> {
    let sidecar = Path::new(sidecar);
    candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            let media = Path::new(candidate);
            let stem_len = sidecar_matches_media(media, sidecar)?;
            let same_folder = media.parent() == sidecar.parent();
            Some((index, (same_folder, stem_len, Reverse(candidate))))
        })
        .max_by_key(|&(_, rank)| rank)
        .map(|(index, _)| index)
}

fn sidecar_matches_media(media: &Path, sidecar: &Path) -> Option<usize> {
    let media_stem = media.file_stem()?.to_str()?;
    let sidecar_stem = sidecar.file_stem()?.to_str()?;
    if sidecar_stem == media_stem {
        return Some(media_stem.len());
    }
    sidecar_stem
        .strip_prefix(media_stem)
        .filter(|suffix| suffix.starts_with('.') || suffix.starts_with('-'))
        .map(|_| media_stem.len())
}

#[cfg(test)]
#[path = "discover_test.rs"]
mod tests;
