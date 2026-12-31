//! Metadata-only recursive walk of one canonical storage root (ADR 0077).
//!
//! The walker never follows symlinks: a symlinked root is rejected up front,
//! symlinks encountered during descent are skipped and counted, and every
//! accepted file is re-canonicalized and required to remain beneath the
//! canonical root. Locators are `/`-joined validated components, so
//! leading-dash filenames pass through untouched and traversal components
//! can never be smuggled into a locator.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;
use std::{fs, io};

use time::OffsetDateTime;
use voom_core::{ProviderRelativeLocator, ScanPatterns, format_iso8601};
use voom_worker_protocol::MAX_PROGRESS_PAYLOAD_BYTES;

use crate::discover::{
    SidecarKind, best_sidecar_candidate, classify_sidecar, matches_media_extension,
};
/// Maximum directory depth the walk descends before counting deeper entries
/// as skipped. Bounds recursion on adversarially deep trees.
const MAX_WALK_DEPTH: usize = 64;

/// Folder at the top of a storage root for originals that were replaced
/// (ADR 0181). Its files are not library files. It is left out at every depth,
/// because one storage root can lie inside another.
const HOLDING_FOLDER: &str = ".voom-held";

/// When more entries of one folder than this cannot be read, only the folder is named.
const MAX_UNREAD_PER_FOLDER: usize = 16;

/// Outcome of one completed root walk.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WalkOutcome {
    /// One entry per discovered primary media file, in deterministic
    /// discovery order (sorted `read_dir` per directory).
    pub candidates: Vec<WalkCandidate>,
    /// Symlinks, non-UTF-8 names, invalid locators, unclassifiable files,
    /// unreadable entries, and depth overflows encountered along the way.
    pub skipped_count: u64,
    /// Files and folders that are there but could not be read, relative to the root. Nothing at or
    /// below them counts as gone (ADR 0077).
    pub unread: Vec<ProviderRelativeLocator>,
}

/// One primary media file plus the sidecars grouped onto it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkCandidate {
    pub primary: WalkFile,
    pub sidecars: Vec<WalkFile>,
}

/// Facts recorded about one file at discovery time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkFile {
    pub locator: ProviderRelativeLocator,
    /// `"dev={dev};ino={ino}"` stat identity string (Unix).
    pub provider_object_identity: String,
    pub size_bytes: u64,
    /// RFC 3339 modification timestamp.
    pub modified_at: String,
    /// Sidecar role (`external_subtitle` | `external_audio` | `nfo` | `poster` | `trailer`);
    /// [`None`] for primaries.
    pub kind: Option<&'static str>,
}

/// Root-level walk failure. Missing, unreadable, symlinked, and non-directory
/// roots abort the whole scan. Everything beneath the root degrades to a
/// counted skip instead, as long as the result can name what was not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RootUnavailable {
    pub message: String,
}

/// Walk `root` metadata-only, classifying primaries against
/// `extension_allowlist` (empty allowlist = the built-in default set).
/// `progress` goes up with every entry, so that the caller sees a walk that hangs.
///
/// # Errors
///
/// Returns [`RootUnavailable`] when the root cannot be scanned at all: it is
/// missing, unreadable, a symlink, or not a directory, or when more paths below it cannot be read
/// than one result can name.
pub fn scan_root(
    root: &Path,
    extension_allowlist: &[String],
    progress: &AtomicU64,
) -> Result<WalkOutcome, RootUnavailable> {
    walk_root(
        root,
        extension_allowlist,
        &ScanPatterns::default(),
        progress,
        &voom_core::ScanScope::Full,
        None,
    )
}

pub(crate) fn walk_root(
    root: &Path,
    extension_allowlist: &[String],
    patterns: &ScanPatterns,
    progress: &AtomicU64,
    scope: &voom_core::ScanScope,
    inventory: Option<tokio::sync::mpsc::Sender<WalkFile>>,
) -> Result<WalkOutcome, RootUnavailable> {
    if let voom_core::ScanScope::Verify(locator) = scope
        && !patterns.selects(locator.as_str())
    {
        return Err(root_unavailable(
            "the include and exclude patterns of the root leave this file out".to_owned(),
        ));
    }
    if matches!(scope, voom_core::ScanScope::Verify(_)) {
        return Err(root_unavailable(
            "verification requires a saved group".to_owned(),
        ));
    }
    // Reject a symlinked root before canonicalization: canonicalize would
    // silently resolve the link and re-point the entire scan.
    let root_metadata = fs::symlink_metadata(root).map_err(|err| {
        root_unavailable(format!("cannot stat scan root {}: {err}", root.display()))
    })?;
    if root_metadata.file_type().is_symlink() {
        return Err(root_unavailable(format!(
            "scan root {} is a symlink",
            root.display()
        )));
    }
    if !root_metadata.is_dir() {
        return Err(root_unavailable(format!(
            "scan root {} is not a directory",
            root.display()
        )));
    }
    let canonical_root = fs::canonicalize(root).map_err(|err| {
        root_unavailable(format!(
            "cannot canonicalize scan root {}: {err}",
            root.display()
        ))
    })?;
    let mut walker = Walker {
        inventory,
        coverage_errors: 0,
        canonical_root,
        extension_allowlist,
        patterns,
        progress,
        outcome: WalkOutcome::default(),
        primary_locators: Vec::new(),
        left_out_primaries: Vec::new(),
        pending_sidecars: Vec::new(),
    };
    let root_dir = walker.canonical_root.clone();
    walker
        .walk_directory(&root_dir, Path::new(""), 0)
        .map_err(|err| root_unavailable(format!("cannot read {}: {err}", root.display())))?;
    walker.finish();
    let unread = &walker.outcome.unread;
    if serde_json::to_vec(unread).map_or(usize::MAX, |json| json.len()) > MAX_PROGRESS_PAYLOAD_BYTES
    {
        let first: Vec<_> = unread
            .iter()
            .take(3)
            .map(ProviderRelativeLocator::as_str)
            .collect();
        return Err(root_unavailable(format!(
            "cannot read {} files and folders below {}, such as {first:?}",
            unread.len(),
            root.display()
        )));
    }
    if walker.coverage_errors != 0 && *scope != voom_core::ScanScope::Full {
        return Err(root_unavailable(format!(
            "incomplete traversal ({} coverage errors)",
            walker.coverage_errors
        )));
    }
    Ok(walker.outcome)
}

/// Check only the named files. A stronger competing stem remains invisible
/// until a new inventory completes.
pub(crate) fn verify_group(
    root: &Path,
    request: &voom_worker_protocol::ScanLibraryRequest,
) -> Result<WalkOutcome, RootUnavailable> {
    let stale = || {
        root_unavailable(
            "inventory membership has changed, run scan --inventory-only again".to_owned(),
        )
    };
    let (voom_core::ScanScope::Verify(target), Some(group)) = (&request.scope, &request.membership)
    else {
        return Err(stale());
    };
    group.validate().map_err(|_| stale())?;
    if &group.primary.provider_relative_locator != target
        || !request.patterns.selects(target.as_str())
        || !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
    {
        return Err(stale());
    }
    let root = fs::canonicalize(root).map_err(|_| stale())?;
    let primaries = [target.as_str().to_owned()];
    let inspect = |member: &voom_core::InventoryMember| -> Result<WalkFile, RootUnavailable> {
        let locator = &member.provider_relative_locator;
        let relative = Path::new(locator.as_str());
        let (is_media, sidecar) = classify(relative, &request.extension_allowlist);
        let kind = sidecar.map(SidecarKind::role);
        if kind != member.kind.as_deref()
            || (kind.is_none() && !is_media)
            || (kind.is_some() && best_sidecar_candidate(&primaries, locator.as_str()).is_none())
        {
            return Err(stale());
        }
        let mut path = root.clone();
        for (depth, part) in locator.as_str().split('/').enumerate() {
            path.push(part);
            let prefix = path
                .strip_prefix(&root)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(stale)?;
            if depth > MAX_WALK_DEPTH
                || request.patterns.excludes(prefix)
                || fs::symlink_metadata(&path)
                    .map_err(|_| stale())?
                    .is_symlink()
            {
                return Err(stale());
            }
        }
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
            || fs::canonicalize(&path).map_err(|_| stale())? != path
        {
            return Err(stale());
        }
        // Stat succeeds even when a reader has lost permission. Open
        // without consuming payload and compare facts from that handle.
        let metadata = fs::File::open(path)
            .and_then(|f| f.metadata())
            .map_err(|_| stale())?;
        if !metadata.is_file()
            || metadata.len() != member.size_bytes
            || object_identity(&metadata).as_ref() != Some(&member.provider_object_identity)
            || modified_at(&metadata).as_ref() != Some(&member.modified_at)
        {
            return Err(stale());
        }
        Ok(WalkFile {
            locator: locator.clone(),
            provider_object_identity: member.provider_object_identity.clone(),
            size_bytes: member.size_bytes,
            modified_at: member.modified_at.clone(),
            kind,
        })
    };
    Ok(WalkOutcome {
        candidates: vec![WalkCandidate {
            primary: inspect(&group.primary)?,
            sidecars: group
                .sidecars
                .iter()
                .map(inspect)
                .collect::<Result<_, _>>()?,
        }],
        ..WalkOutcome::default()
    })
}

fn classify(path: &Path, allowlist: &[String]) -> (bool, Option<SidecarKind>) {
    let is_media = matches_media_extension(path, allowlist);
    // A library of sound files can allow ogg for its main files.
    let sidecar = classify_sidecar(path).filter(|kind| *kind != SidecarKind::Audio || !is_media);
    (is_media, sidecar)
}

fn root_unavailable(message: String) -> RootUnavailable {
    RootUnavailable { message }
}

struct Walker<'a> {
    inventory: Option<tokio::sync::mpsc::Sender<WalkFile>>,
    coverage_errors: u64,
    canonical_root: PathBuf,
    extension_allowlist: &'a [String],
    patterns: &'a ScanPatterns,
    progress: &'a AtomicU64,
    outcome: WalkOutcome,
    /// Locator of every accepted primary, parallel to
    /// `outcome.candidates`; drives longest-stem sidecar matching.
    primary_locators: Vec<String>,
    /// Main files that the patterns leave out. Their sidecars belong to them, and not to the next
    /// best main file.
    left_out_primaries: Vec<String>,
    /// Sidecars found before their primary could exist (sorted `read_dir`
    /// order is not stem order); attached in one post-walk pass, mirroring
    /// the control-plane discovery this logic replaces.
    pending_sidecars: Vec<(String, WalkFile)>,
}

impl Walker<'_> {
    fn skip(&mut self) {
        self.outcome.skipped_count += 1;
    }

    fn incomplete(&mut self) {
        self.coverage_errors += 1;
        self.skip();
    }

    /// Counts a path as skipped, and remembers it unless it does not exist any more.
    fn skip_unread(&mut self, relative: &Path, error: &io::Error) {
        self.incomplete();
        if error.kind() != io::ErrorKind::NotFound
            && let Some(Ok(locator)) = relative.to_str().map(build_relative_locator)
        {
            self.outcome.unread.push(locator);
        }
    }

    /// Walks what can be read. The error says that `dir` was not read, or not to its end.
    fn walk_directory(&mut self, dir: &Path, relative_dir: &Path, depth: usize) -> io::Result<()> {
        if depth >= MAX_WALK_DEPTH {
            self.incomplete();
            return Ok(());
        }
        self.walk_entries(fs::read_dir(dir)?, relative_dir, depth)
    }

    fn walk_entries(
        &mut self,
        directory: impl Iterator<Item = io::Result<fs::DirEntry>>,
        relative_dir: &Path,
        depth: usize,
    ) -> io::Result<()> {
        let mut entries = Vec::new();
        let mut result = Ok(());
        for entry in directory {
            self.progress.fetch_add(1, Ordering::Relaxed);
            match entry {
                Ok(entry) => entries.push(entry),
                Err(error) => result = Err(error),
            }
        }
        entries.sort_by_key(std::fs::DirEntry::file_name);
        let named_before = self.outcome.unread.len();
        let mut unread_here = 0;
        for entry in &entries {
            if self
                .inventory
                .as_ref()
                .is_some_and(tokio::sync::mpsc::Sender::is_closed)
            {
                return Err(io::Error::other("inventory receiver closed"));
            }
            if let Err(error) = self.walk_entry(entry, relative_dir, depth) {
                self.skip_unread(&relative_dir.join(entry.file_name()), &error);
                unread_here += usize::from(error.kind() != io::ErrorKind::NotFound);
            }
            self.progress.fetch_add(1, Ordering::Relaxed);
        }
        if depth > 0 && unread_here > MAX_UNREAD_PER_FOLDER {
            self.outcome.unread.truncate(named_before);
            return Err(io::Error::other("many entries could not be read"));
        }
        result
    }

    /// An error says that the entry is there but could not be read, or that it is gone.
    fn walk_entry(
        &mut self,
        entry: &fs::DirEntry,
        relative_dir: &Path,
        depth: usize,
    ) -> io::Result<()> {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            // Locators are Strings: a non-UTF-8 filename cannot be named.
            self.incomplete();
            return Ok(());
        };
        let child_relative = relative_dir.join(name);
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            // Never followed, whether the target lies inside or outside the
            // root: the walk descends real directories only.
            self.skip();
            return Ok(());
        }
        if file_type.is_dir() {
            if name.eq_ignore_ascii_case(HOLDING_FOLDER) {
                return Ok(());
            }
            if child_relative
                .to_str()
                .is_some_and(|path| self.patterns.excludes(path))
            {
                self.skip();
                return Ok(());
            }
            return self.walk_directory(&entry.path(), &child_relative, depth + 1);
        }
        if !file_type.is_file() {
            // FIFOs, sockets, and devices are not scan candidates.
            self.skip();
            return Ok(());
        }
        let Some(relative) = child_relative.to_str() else {
            self.incomplete();
            return Ok(());
        };
        let (is_media, sidecar) = classify(Path::new(relative), self.extension_allowlist);
        let is_primary = is_media && sidecar.is_none();
        if self.patterns.excludes(relative) || (is_primary && !self.patterns.selects(relative)) {
            self.skip();
            if is_primary {
                self.left_out_primaries.push(relative.to_owned());
            }
            return Ok(());
        }
        // Defense-in-depth: re-resolve the file and require it to still sit
        // beneath the canonical root, so a concurrent rename or symlink swap
        // cannot redirect the scan outside the tree being scanned.
        let canonical_child = fs::canonicalize(entry.path())?;
        if joined_escapes_root(&self.canonical_root, &canonical_child) {
            self.incomplete();
            return Ok(());
        }
        let metadata = entry.metadata()?;
        let Ok(locator) = build_relative_locator(relative) else {
            self.incomplete();
            return Ok(());
        };
        let modified_at = modified_at(&metadata)
            .ok_or_else(|| io::Error::other("the modification time cannot be used"))?;
        let provider_object_identity = object_identity(&metadata)
            .ok_or_else(|| io::Error::other("the file has no inode number"))?;
        let size_bytes = metadata.len();
        if let Some(kind) = sidecar {
            self.pending_sidecars.push((
                relative.to_owned(),
                WalkFile {
                    locator,
                    provider_object_identity,
                    size_bytes,
                    modified_at,
                    kind: Some(kind.role()),
                },
            ));
        } else if is_media {
            let primary = WalkFile {
                locator,
                provider_object_identity,
                size_bytes,
                modified_at,
                kind: None,
            };
            if let Some(sender) = &self.inventory {
                sender
                    .blocking_send(primary.clone())
                    .map_err(|_| io::Error::other("inventory receiver closed"))?;
            }
            self.primary_locators.push(relative.to_owned());
            self.outcome.candidates.push(WalkCandidate {
                primary,
                sidecars: Vec::new(),
            });
        } else {
            // Neither primary media nor a known sidecar role.
            self.skip();
        }
        Ok(())
    }

    /// Attach every queued sidecar now that the full primary set is known,
    /// then impose deterministic ordering: candidates and their sidecars are
    /// sorted by locator, as the control-plane discovery sorted them.
    fn finish(&mut self) {
        let mut primaries = std::mem::take(&mut self.primary_locators);
        primaries.append(&mut self.left_out_primaries);
        for (relative, sidecar) in std::mem::take(&mut self.pending_sidecars) {
            self.progress.fetch_add(1, Ordering::Relaxed);
            match best_sidecar_candidate(&primaries, &relative)
                .and_then(|index| self.outcome.candidates.get_mut(index))
            {
                Some(candidate) => candidate.sidecars.push(sidecar),
                // A sidecar with no main file in this scan to attach to is a leftover.
                None => self.skip(),
            }
        }
        self.outcome.candidates.sort_by(|left, right| {
            left.primary
                .locator
                .as_str()
                .cmp(right.primary.locator.as_str())
        });
        for candidate in &mut self.outcome.candidates {
            candidate
                .sidecars
                .sort_by(|left, right| left.locator.as_str().cmp(right.locator.as_str()));
        }
    }
}

/// True when `candidate` (already canonicalized, so free of `.`/`..`) does
/// not sit beneath the canonical root.
#[must_use]
pub fn joined_escapes_root(canonical_root: &Path, candidate: &Path) -> bool {
    !candidate.starts_with(canonical_root)
}

/// Marker for a locator that failed component or shape validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocatorRejected;

/// Build and validate a provider-relative locator from a `/`-joined relative
/// path. Every component is checked against `.` / `..` / empty / NUL as
/// defense-in-depth beneath `ProviderRelativeLocator::new`'s own validation,
/// so a hostile filename can never smuggle traversal into a locator.
///
/// # Errors
///
/// Returns [`LocatorRejected`] when any component is unsafe or the joined
/// string fails `ProviderRelativeLocator::new`.
pub fn build_relative_locator(relative: &str) -> Result<ProviderRelativeLocator, LocatorRejected> {
    if !relative.split('/').all(component_is_safe) {
        return Err(LocatorRejected);
    }
    ProviderRelativeLocator::new(relative.to_owned()).map_err(|_| LocatorRejected)
}

/// Defense-in-depth check for one locator path component: non-empty, NUL-free,
/// and never `.` or `..`.
#[must_use]
pub fn component_is_safe(component: &str) -> bool {
    !component.is_empty() && component != "." && component != ".." && !component.contains('\0')
}

// The shared call site treats identity as fallible, so the Unix
// implementation keeps the `Option` shape even though it always succeeds.
#[cfg(unix)]
#[expect(clippy::unnecessary_wraps)]
fn object_identity(metadata: &fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("dev={};ino={}", metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn object_identity(_metadata: &fs::Metadata) -> Option<String> {
    // Without Unix stat facts the worker cannot build a truthful identity
    // string; the file degrades to a counted skip rather than fabricating one.
    None
}

fn modified_at(metadata: &fs::Metadata) -> Option<String> {
    let modified = metadata.modified().ok()?;
    let since_epoch = modified.duration_since(UNIX_EPOCH).ok()?;
    let secs = i64::try_from(since_epoch.as_secs()).ok()?;
    let timestamp = OffsetDateTime::from_unix_timestamp(secs).ok()?;
    let stamped = timestamp
        .replace_nanosecond(since_epoch.subsec_nanos())
        .ok()?;
    Some(format_iso8601(stamped))
}

#[cfg(test)]
#[path = "walk_test.rs"]
mod tests;
