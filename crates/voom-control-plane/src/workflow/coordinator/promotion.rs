//! Terminal-artifact placement: promote scoped chain-tip artifacts out of their
//! working dirs into the operator's `--output-dir`, add-only, repointing each
//! artifact's durable location at the promoted path.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Component, Path, PathBuf};

use same_file::Handle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voom_core::{
    FileAssetId, FileLocationId, FileVersionId, ProviderRelativeLocator, StorageRootId, VoomError,
};
use voom_policy::{PolicyInputSetDraft, TargetRef};
use voom_store::repo::execution::workflow_summaries::FilePhaseSummary;
use voom_store::repo::media::artifacts::CommitPlacementState;
use voom_store::repo::media::identity::{FileLocation, FileLocationAddress, SqliteIdentityRepo};
use voom_store::repo::media::original_swaps::OriginalSwapState;

use crate::ControlPlane;
use crate::artifact::fs::{canonical_existing_file_no_symlink, observe_regular_file};
use crate::cases::commit_tx;
use crate::workflow::coordinator::finalize::WorkingDirArtifact;
use voom_store::tx::{begin_read_only, begin_write_first};

/// The `<staging root>/.committed/<family>` directory a result was committed into, or
/// `None` for a path outside one.
///
/// Read from the result's own address: the owner node commits into the root that
/// `default_staging_root_id` named at the time, so no setting has to repeat it. An
/// operator's own folders can have these names too, so the path alone does not show
/// that a result is still staged; see `staged_working_dir`.
fn working_dir(path: &Path) -> Option<PathBuf> {
    let parts = path.components().collect::<Vec<_>>();
    let end = parts.windows(2).rposition(|pair| {
        pair[0].as_os_str() == ".committed"
            && ["transcode", "remux", "audio"]
                .iter()
                .any(|family| pair[1].as_os_str() == *family)
    })? + 2;
    (end < parts.len()).then(|| parts[..end].iter().collect())
}

/// Storage root, address in it, and absolute path.
type PromotionTarget = (StorageRootId, ProviderRelativeLocator, PathBuf);

/// The file from which a result gets its place in the output folder.
enum PromotionSource {
    /// The file that was converted.
    Original(PathBuf),
    /// The result itself, such as extracted audio, which has no earlier version.
    Result(PathBuf),
}

impl PromotionSource {
    fn path(&self) -> &Path {
        match self {
            Self::Original(path) | Self::Result(path) => path,
        }
    }

    /// Only a converted file takes over a title.
    fn title(&self) -> Option<OsString> {
        match self {
            Self::Original(path) => path.file_stem().map(OsStr::to_owned),
            Self::Result(_) => None,
        }
    }
}

/// `Film.mkv`, then `Film.2.mkv`, `Film.3.mkv` and so on.
fn delivered_name(title: &OsStr, number: u32, extension: Option<&OsStr>) -> OsString {
    let mut name = title.to_owned();
    if number > 1 {
        name.push(format!(".{number}"));
    }
    if let Some(extension) = extension {
        name.push(".");
        name.push(extension);
    }
    name
}

/// The longest directory path shared by every input, compared component-wise
/// (purely lexical — no filesystem access). Empty when the inputs share no
/// leading component or the slice is empty.
fn longest_common_dir(dirs: &[PathBuf]) -> PathBuf {
    let mut iter = dirs.iter();
    let Some(first) = iter.next() else {
        return PathBuf::new();
    };
    let mut common: Vec<Component> = first.components().collect();
    for dir in iter {
        let shared = common
            .iter()
            .zip(dir.components())
            .take_while(|(a, b)| *a == b)
            .count();
        common.truncate(shared);
    }
    common.iter().collect()
}

fn promotion_common_root(source_root: &Path, source_dirs: &[PathBuf]) -> PathBuf {
    if source_root.as_os_str().is_empty() {
        longest_common_dir(source_dirs)
    } else {
        source_root.to_path_buf()
    }
}

/// Where a result goes below the output directory. `auxiliary_root` is the folder shared
/// by the batch's sidecars, relative to the working directory each was committed into.
fn promotion_relative_dir(
    source_dir: Option<&Path>,
    source_root: &Path,
    branch_source_dir: Option<&Path>,
    auxiliary_root: &Path,
    working_root: &Path,
) -> PathBuf {
    let branch_relative = branch_source_dir
        .and_then(|dir| dir.strip_prefix(source_root).ok())
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let Some(source_dir) = source_dir else {
        return branch_relative;
    };
    if let Ok(inside_working) = source_dir.strip_prefix(working_root)
        && let Ok(relative) = inside_working.strip_prefix(auxiliary_root)
    {
        return branch_relative.join(relative);
    }
    if !source_root.as_os_str().is_empty()
        && let Ok(relative) = source_dir.strip_prefix(source_root)
    {
        return relative.to_path_buf();
    }
    source_dir
        .strip_prefix(working_root)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

pub(super) fn ensure_unique_selected_branch_ids(
    branch_ids: &[(FileVersionId, String)],
) -> Result<(), VoomError> {
    let mut seen = HashMap::with_capacity(branch_ids.len());
    for &(file_version_id, ref branch_id) in branch_ids {
        if let Some(previous) = seen.insert(branch_id.as_str(), file_version_id) {
            if previous == file_version_id {
                return Err(VoomError::Config(format!(
                    "selected file version {file_version_id} appears more than once with branch id \
                     `{branch_id}`; phase-barrier summaries require one row per selected file"
                )));
            }
            return Err(VoomError::Config(format!(
                "selected file versions {previous} and {file_version_id} both derive branch id \
                 `{branch_id}`; phase-barrier summaries require a unique branch id per file"
            )));
        }
    }
    Ok(())
}

/// The basename is fixed by the source. Parent identity catches bind mounts,
/// whose canonical path spellings remain different despite naming one entry.
fn reject_same_promotion_entry(
    current: &Path,
    dest: &Path,
    source_present: bool,
) -> Result<(), VoomError> {
    let same_entry = if current == dest {
        true
    } else if source_present {
        let source_parent = current.parent().unwrap_or_else(|| Path::new("."));
        let dest_parent = dest.parent().unwrap_or_else(|| Path::new("."));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let source_directory = std::fs::metadata(source_parent).map_err(|error| {
                VoomError::ArtifactUnavailable(format!(
                    "identify promotion source directory {}: {error}",
                    source_parent.display()
                ))
            })?;
            let dest_directory = std::fs::metadata(dest_parent).map_err(|error| {
                VoomError::ArtifactUnavailable(format!(
                    "identify promotion output directory {}: {error}",
                    dest_parent.display()
                ))
            })?;
            (source_directory.dev(), source_directory.ino())
                == (dest_directory.dev(), dest_directory.ino())
        }
        #[cfg(not(unix))]
        {
            let source_directory = Handle::from_path(source_parent).map_err(|error| {
                VoomError::ArtifactUnavailable(format!(
                    "identify promotion source directory {}: {error}",
                    source_parent.display()
                ))
            })?;
            let dest_directory = Handle::from_path(dest_parent).map_err(|error| {
                VoomError::ArtifactUnavailable(format!(
                    "identify promotion output directory {}: {error}",
                    dest_parent.display()
                ))
            })?;
            source_directory == dest_directory
        }
    } else {
        false
    };
    if same_entry {
        return Err(VoomError::Config(
            "promotion source and destination name the same entry".to_owned(),
        ));
    }
    Ok(())
}

/// Move a terminal artifact into its promoted destination, add-only.
///
/// Existing regular destinations require source byte equality. Historical
/// source-absent recovery is verified by the caller against durable identity.
/// Publication copies into an independent, locked temp sibling and retains the
/// source until address/placement commit.
async fn move_terminal_artifact(
    current: &Path,
    dest: &Path,
    location_id: FileLocationId,
) -> Result<PathBuf, VoomError> {
    canonical_existing_file_no_symlink(current).await?;
    match tokio::fs::symlink_metadata(dest).await {
        Ok(dest_meta) => {
            let destination = resolve_existing_destination(current, dest, &dest_meta).await?;
            let temp_path = copy_temp_path(dest, location_id);
            remove_existing_promotion_temp(&temp_path).await?;
            return Ok(destination);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(VoomError::Config(format!(
                "stat promotion destination {}: {err}",
                dest.display()
            )));
        }
    }
    let temp_path = copy_temp_path(dest, location_id);
    copy_terminal_artifact(current, dest, &temp_path).await
}

async fn copy_terminal_artifact(
    current: &Path,
    dest: &Path,
    temp_path: &Path,
) -> Result<PathBuf, VoomError> {
    let (temp, result) = loop {
        let (temp, fresh) = PromotionTempOwnership::acquire(temp_path).await?;
        let result = match tokio::fs::symlink_metadata(dest).await {
            Ok(dest_meta) => resolve_existing_destination(current, dest, &dest_meta).await,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !fresh {
                    // A former reader of this partial can retain its descriptor after chmod.
                    // Detach it under the lock before writing any new source bytes. An interrupted
                    // delivery under another number can still have it as its file.
                    remove_promotion_temp(temp_path).await?;
                    continue;
                }
                copy_into_place(current, dest, &temp)
                    .await
                    .map(|()| dest.to_path_buf())
            }
            Err(error) => Err(VoomError::Config(format!(
                "stat promotion destination {}: {error}",
                dest.display()
            ))),
        };
        break (temp, result);
    };
    let cleanup = remove_promotion_temp(&temp.path).await;
    match result {
        Ok(destination) => {
            cleanup?;
            Ok(destination)
        }
        Err(source) => {
            if let Err(cleanup_error) = cleanup {
                tracing::warn!(
                    temp = %temp_path.display(),
                    error = %cleanup_error,
                    "failed to remove a promotion temp after placement failed"
                );
            }
            Err(source)
        }
    }
}

/// Classify a pre-existing promotion destination: a resumed/interrupted promotion
/// of this artifact (repoint) versus a genuine foreign collision (fail).
async fn resolve_existing_destination(
    current: &Path,
    dest: &Path,
    dest_meta: &std::fs::Metadata,
) -> Result<PathBuf, VoomError> {
    canonical_existing_file_no_symlink(current).await?;
    if dest_meta.file_type().is_file()
        && same_file::is_same_file(current, dest).map_err(|error| {
            VoomError::Config(format!(
                "identify promotion destination {}: {error}",
                dest.display()
            ))
        })?
    {
        return Err(VoomError::Config(format!(
            "promotion source and destination identify the same file: {}",
            dest.display()
        )));
    }
    if dest_meta.file_type().is_file() && files_have_equal_contents(current, dest).await? {
        tracing::info!(
            source = %current.display(),
            destination = %dest.display(),
            "recovered an interrupted promotion; the source is \
             already copied to the destination"
        );
        return Ok(dest.to_path_buf());
    }
    Err(VoomError::Config(format!(
        "promotion destination already exists: {}",
        dest.display()
    )))
}

/// Whether two files hold identical bytes. Size-first (a cheap reject), then a
/// chunked streaming compare so a multi-GB media artifact is never loaded whole.
async fn files_have_equal_contents(a: &Path, b: &Path) -> Result<bool, VoomError> {
    let len_a = tokio::fs::metadata(a)
        .await
        .map_err(|err| VoomError::Config(format!("stat {} to compare: {err}", a.display())))?
        .len();
    let len_b = tokio::fs::metadata(b)
        .await
        .map_err(|err| VoomError::Config(format!("stat {} to compare: {err}", b.display())))?
        .len();
    if len_a != len_b {
        return Ok(false);
    }
    let mut file_a = tokio::fs::File::open(a)
        .await
        .map_err(|err| VoomError::Config(format!("open {} to compare: {err}", a.display())))?;
    let mut file_b = tokio::fs::File::open(b)
        .await
        .map_err(|err| VoomError::Config(format!("open {} to compare: {err}", b.display())))?;
    let mut buf_a = vec![0u8; 64 * 1024];
    let mut buf_b = vec![0u8; 64 * 1024];
    let mut remaining = len_a;
    while remaining > 0 {
        let chunk_len = remaining.min(buf_a.len() as u64);
        let chunk = usize::try_from(chunk_len)
            .map_err(|_| VoomError::Internal(format!("compare chunk {chunk_len} exceeds usize")))?;
        file_a
            .read_exact(&mut buf_a[..chunk])
            .await
            .map_err(|err| VoomError::Config(format!("read {} to compare: {err}", a.display())))?;
        file_b
            .read_exact(&mut buf_b[..chunk])
            .await
            .map_err(|err| VoomError::Config(format!("read {} to compare: {err}", b.display())))?;
        if buf_a[..chunk] != buf_b[..chunk] {
            return Ok(false);
        }
        remaining -= chunk_len;
    }
    Ok(true)
}

/// The temporary name that old versions used. Only the search for their
/// interrupted deliveries (ADR 0143) needs it.
fn promotion_temp_path(dest: &Path, location_id: FileLocationId) -> Result<PathBuf, VoomError> {
    let file_name = dest.file_name().ok_or_else(|| {
        VoomError::Internal(format!(
            "promotion destination has no file name: {}",
            dest.display()
        ))
    })?;
    let mut temp_name = OsString::from(".voom-promote.");
    temp_name.push(file_name);
    temp_name.push(format!(".location-{}.partial", location_id.0));
    Ok(dest.with_file_name(temp_name))
}

/// Durable hidden temp sibling for publication. The location id makes the
/// name stable across retries, also when the destination gets another number,
/// and distinct across artifacts. So resume reclaims an interrupted copy instead
/// of allocating another full-size partial. The file also carries the exclusive
/// lock that prevents concurrent resumes from unlinking or republishing each
/// other's partial copy.
fn copy_temp_path(dest: &Path, id: FileLocationId) -> PathBuf {
    dest.with_file_name(format!(".voom-promote.location-{}.partial", id.0))
}

struct PromotionTempOwnership {
    path: PathBuf,
    file: File,
}

impl PromotionTempOwnership {
    async fn acquire(path: &Path) -> Result<(Self, bool), VoomError> {
        let open_error =
            |error| VoomError::Config(format!("open promotion temp {}: {error}", path.display()));
        loop {
            let (file, fresh) = match open_promotion_temp_file(path, true) {
                Ok(file) => (file, true),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    match open_promotion_temp_file(path, false) {
                        Ok(file) => (file, false),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(open_error(error)),
                    }
                }
                Err(error) => return Err(open_error(error)),
            };
            if let Some(ownership) = Self::lock_and_validate(path, file).await? {
                return Ok((ownership, fresh));
            }
        }
    }

    async fn lock_and_validate(path: &Path, file: File) -> Result<Option<Self>, VoomError> {
        let display_path = path.to_path_buf();
        let file = tokio::task::spawn_blocking(move || {
            file.lock()?;
            Ok::<File, std::io::Error>(file)
        })
        .await
        .map_err(|error| {
            VoomError::Internal(format!(
                "join promotion temp lock for {}: {error}",
                display_path.display()
            ))
        })?
        .map_err(|error| {
            VoomError::Config(format!(
                "lock promotion temp {}: {error}",
                display_path.display()
            ))
        })?;
        Self::validate_locked(path, file).await
    }

    async fn validate_locked(path: &Path, file: File) -> Result<Option<Self>, VoomError> {
        let path_metadata = match tokio::fs::symlink_metadata(path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(VoomError::Config(format!(
                    "stat locked promotion temp {}: {error}",
                    path.display()
                )));
            }
        };
        if !path_metadata.file_type().is_file() {
            return Err(VoomError::Config(format!(
                "promotion temp is not a regular file: {}",
                path.display()
            )));
        }
        let owned_file = file.try_clone().map_err(|error| {
            VoomError::Config(format!(
                "clone owned promotion temp {}: {error}",
                path.display()
            ))
        })?;
        let owned_handle = Handle::from_file(owned_file).map_err(|error| {
            VoomError::Config(format!(
                "identify owned promotion temp {}: {error}",
                path.display()
            ))
        })?;
        let path_handle = Handle::from_path(path).map_err(|error| {
            VoomError::Config(format!(
                "identify promotion temp path {}: {error}",
                path.display()
            ))
        })?;
        Ok((owned_handle == path_handle).then(|| Self {
            path: path.to_path_buf(),
            file,
        }))
    }

    fn require_single_link(&self) -> Result<(), VoomError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = self.file.metadata().map_err(|error| {
                VoomError::Config(format!(
                    "stat owned promotion temp {}: {error}",
                    self.path.display()
                ))
            })?;
            if metadata.nlink() == 1 {
                return Ok(());
            }
        }
        Err(VoomError::Config(format!(
            "cannot prove promotion temp {} has a single hard link",
            self.path.display()
        )))
    }
}

#[cfg(unix)]
fn open_promotion_temp_file(path: &Path, create: bool) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create_new(create)
        .mode(0o600)
        .truncate(false)
        .read(true)
        .write(create)
        // A read-only open of a planted FIFO would otherwise block until a writer
        // appears; validation rejects the nonregular file once it is opened.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_promotion_temp_file(_path: &Path, _create: bool) -> std::io::Result<File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "cannot open promotion temp without following symlinks",
    ))
}

async fn remove_promotion_temp(temp: &Path) -> Result<(), VoomError> {
    match tokio::fs::remove_file(temp).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VoomError::Config(format!(
            "remove owned promotion temp {}: {error}",
            temp.display()
        ))),
    }
}

async fn remove_existing_promotion_temp(temp: &Path) -> Result<(), VoomError> {
    match tokio::fs::symlink_metadata(temp).await {
        Ok(metadata) if metadata.is_file() => loop {
            let file = match open_promotion_temp_file(temp, false) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => {
                    return Err(VoomError::Config(format!(
                        "open existing promotion temp {}: {error}",
                        temp.display()
                    )));
                }
            };
            if let Some(_ownership) = PromotionTempOwnership::lock_and_validate(temp, file).await? {
                return remove_promotion_temp(temp).await;
            }
        },
        Ok(_) => Err(VoomError::Config(format!(
            "promotion temp is not a regular file: {}",
            temp.display()
        ))),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidFilename
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(VoomError::Config(format!(
            "stat promotion temp {}: {error}",
            temp.display()
        ))),
    }
}

/// Historical recovery proves the destination, not ownership of arbitrary
/// partial bytes. Only its same-inode sibling can be reclaimed safely.
async fn remove_associated_promotion_temp(temp: &Path, dest: &Path) {
    if let Err(error) = try_remove_associated_promotion_temp(temp, dest).await {
        tracing::warn!(temp = %temp.display(), error = %error,
            "leaving an optional historical partial after inspection or cleanup failed");
    }
}

async fn try_remove_associated_promotion_temp(temp: &Path, dest: &Path) -> Result<(), VoomError> {
    match tokio::fs::symlink_metadata(temp).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            tracing::warn!(temp = %temp.display(), error = %error,
                "leaving an uninspectable optional historical partial alone");
            return Ok(());
        }
    }
    // Unproved partials are preserved, including unreadable or locked files.
    // Only a plausible destination alias needs the existing ownership lock.
    let file = match File::open(temp) {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(temp = %temp.display(), error = %error,
                "leaving a historical partial whose identity cannot be inspected");
            return Ok(());
        }
    };
    let owned = file
        .try_clone()
        .and_then(Handle::from_file)
        .map_err(|error| {
            VoomError::Config(format!("identify historical promotion temp: {error}"))
        })?;
    let destination = Handle::from_path(dest).map_err(|error| {
        VoomError::Config(format!(
            "identify historical promotion destination: {error}"
        ))
    })?;
    if owned != destination {
        return Ok(());
    }
    if let Err(error) = file.try_lock() {
        tracing::warn!(temp = %temp.display(), error = %error,
            "leaving a busy or un-lockable optional historical partial alone");
        return Ok(());
    }
    let Some(_ownership) = PromotionTempOwnership::validate_locked(temp, file).await? else {
        return Ok(());
    };
    let destination = Handle::from_path(dest).map_err(|error| {
        VoomError::Config(format!(
            "revalidate historical promotion destination: {error}"
        ))
    })?;
    if owned == destination
        && let Err(error) = remove_promotion_temp(temp).await
    {
        tracing::warn!(temp = %temp.display(), error = %error,
            "leaving an associated historical partial after cleanup failed");
    }
    Ok(())
}

/// Remove a promoted artifact's source once its bytes are safe at the
/// destination. Best-effort: the promotion's commit is the durable location
/// repoint, so a failed cleanup is logged, not fatal, and cannot wedge a resume.
async fn remove_promoted_source(current: &Path) {
    if let Err(err) = tokio::fs::remove_file(current).await {
        if err.kind() == std::io::ErrorKind::NotFound {
            return;
        }
        tracing::warn!(
            source = %current.display(),
            error = %err,
            "promoted terminal artifact is placed at its destination but removing \
             the source failed; leaving an orphaned source in the working dir"
        );
    }
}

/// Place a terminal artifact at `dest` across filesystems without exposing a
/// partial file or replacing a concurrent destination.
async fn copy_into_place(
    current: &Path,
    dest: &Path,
    temp: &PromotionTempOwnership,
) -> Result<(), VoomError> {
    temp.require_single_link()?;
    let copy_result = async {
        let mut source = tokio::fs::File::open(current).await?;
        let mut target = tokio::fs::File::from_std(temp.file.try_clone()?);
        tokio::io::copy(&mut source, &mut target).await?;
        target.flush().await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let source_meta = source.metadata().await?;
            let target_meta = target.metadata().await?;
            let mut mode = source_meta.mode() & 0o777;
            // Owner/group grants apply to those identities, not to an unrelated
            // identity inherited in the output directory.
            let other = mode & 0o007;
            if source_meta.uid() != target_meta.uid() {
                mode &= 0o077 | (other << 6);
            }
            if source_meta.gid() != target_meta.gid() {
                mode &= 0o707 | (other << 3);
            }
            target
                .set_permissions(std::fs::Permissions::from_mode(mode))
                .await?;
        }
        target.sync_all().await
    }
    .await;
    if let Err(err) = copy_result {
        return Err(VoomError::Config(format!(
            "copy terminal artifact {} -> {}: {err}",
            current.display(),
            temp.path.display()
        )));
    }
    match tokio::fs::hard_link(&temp.path, dest).await {
        Ok(()) => Ok(()),
        Err(error) => match tokio::fs::symlink_metadata(dest).await {
            Ok(dest_meta) => resolve_existing_destination(current, dest, &dest_meta)
                .await
                .map(|_| ()),
            Err(_) => Err(VoomError::Config(format!(
                "place terminal artifact {} -> {} without replacement: {error}",
                temp.path.display(),
                dest.display()
            ))),
        },
    }
}

impl ControlPlane {
    /// Warn once when a skipped chain tip is a `staged` result: without an output
    /// dir or outside a working dir, it never reaches an output root (ADR 0103
    /// section 5).
    /// `placed`, `retained` and record-less tips are expected skips and stay
    /// silent. Log only: the run's outcome and events do not change.
    async fn warn_if_staged_tip_is_skipped(&self, artifact: &WorkingDirArtifact, current: &Path) {
        let record = match self
            .artifacts()
            .get_commit_record_by_result_location(artifact.location_id)
            .await
        {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(
                    location = %current.display(),
                    %error,
                    "could not read the commit record of a tip skipped by promotion"
                );
                return;
            }
        };
        if let Some(record) = record
            && record.placement_state == Some(CommitPlacementState::Staged)
        {
            tracing::warn!(
                commit_record = %record.id,
                location = %current.display(),
                "skipped a staged result: no output directory was given, or it is \
                 outside a promotion working dir; it was never promoted to an output root"
            );
        }
    }

    /// Promote scoped terminal (chain-tip) artifacts out of their working dirs
    /// into the operator's `--output-dir`, repointing each artifact's durable
    /// location at the promoted path so the chain tip resolves there.
    ///
    /// `location_ids` is the run/resume scope: file-phase produced locations plus
    /// succeeded ticket result locations for sidecar outputs. Only a version that
    /// is its asset's chain tip is promoted; intermediate artifacts stay in the
    /// working dir. Idempotent: once promoted, a location no longer lives under a
    /// working dir, so a re-run or resume skips it (silently, unless its commit
    /// record is still `staged`; see `warn_if_staged_tip_is_skipped`). Mirrors the commit's add-only
    /// contract — a destination collision fails the run.
    pub(super) async fn promote_terminal_artifacts(
        &self,
        output_dir: Option<&Path>,
        location_ids: &[FileLocationId],
        source_root: &Path,
        branch_source_dir: Option<&Path>,
    ) -> Result<(), VoomError> {
        let tips = self
            .resolve_scoped_promotion_tips(location_ids, output_dir)
            .await?;
        let Some(output_dir) = output_dir else {
            return Ok(());
        };
        if tips.iter().all(|(_, _, working)| working.is_none()) {
            return Ok(());
        }
        // Pass 1: collect terminal artifacts and their original source dirs.
        // Primary outputs mirror the owning branch below the job-wide source
        // root. Sidecars prepend the same branch subtree, then retain any
        // operation-relative subtree needed to distinguish multiple outputs.
        let mut candidates = Vec::new();
        let mut source_dirs = Vec::new();
        let mut auxiliary_dirs = Vec::new();
        for (artifact, current, working) in tips {
            let source = self
                .scoped_promotion_source(
                    &artifact,
                    location_ids,
                    working.as_ref().map(|_| current.as_path()),
                )
                .await?;
            let title = source.as_ref().and_then(PromotionSource::title);
            let source_dir = source.and_then(|source| Some(source.path().parent()?.to_path_buf()));
            if let Some(dir) = &source_dir {
                source_dirs.push(dir.clone());
                auxiliary_dirs.extend(
                    self.auxiliary_source_dir(artifact.location_id, dir, working.as_deref())
                        .await?,
                );
            }
            if let Some(working) = working {
                candidates.push((artifact, current, working, source_dir, title));
            }
        }
        let common_root = promotion_common_root(source_root, &source_dirs);
        let auxiliary_root = longest_common_dir(&auxiliary_dirs);
        // Pre-upgrade retries calculated layout from only the remaining tips.
        // Keep that exact alternate candidate for source-absent historical proof.
        let legacy_source_dirs = candidates
            .iter()
            .filter_map(|(_, _, _, source_dir, _)| source_dir.clone())
            .collect::<Vec<_>>();
        let legacy_common_root = promotion_common_root(source_root, &legacy_source_dirs);
        let legacy_auxiliary_dirs = candidates
            .iter()
            .filter_map(|(_, _, working, source_dir, _)| {
                let inside_working = source_dir.as_ref()?.strip_prefix(working).ok()?;
                Some(inside_working.to_path_buf())
            })
            .collect::<Vec<_>>();
        let legacy_auxiliary_root = longest_common_dir(&legacy_auxiliary_dirs);
        // Pass 2: move each terminal artifact under its branch-scoped mirrored
        // subtree. An unknown artifact source still uses the branch subtree.
        for (artifact, current, working, source_dir, title) in candidates {
            let relative = promotion_relative_dir(
                source_dir.as_deref(),
                &common_root,
                branch_source_dir,
                &auxiliary_root,
                &working,
            );
            let dest_dir = output_dir.join(&relative);
            let legacy_relative = promotion_relative_dir(
                source_dir.as_deref(),
                &legacy_common_root,
                branch_source_dir,
                &legacy_auxiliary_root,
                &working,
            );
            let legacy_dest_dir = output_dir.join(legacy_relative);
            self.promote_artifact(
                &artifact,
                &current,
                &dest_dir,
                Some(&legacy_dest_dir),
                title.as_deref(),
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn promotion_source_root(
        &self,
        input: &PolicyInputSetDraft,
    ) -> Result<PathBuf, VoomError> {
        let mut source_dirs = Vec::new();
        for snapshot in &input.media_snapshots {
            let TargetRef::FileVersion { id } = snapshot.target else {
                continue;
            };
            let version = self.identity().get_file_version(id).await?.ok_or_else(|| {
                VoomError::NotFound(format!("promotion source file version {id}"))
            })?;
            let source_dir = self
                .asset_source_path(version.file_asset_id)
                .await?
                .and_then(|path| path.parent().map(Path::to_path_buf));
            if let Some(source_dir) = source_dir {
                source_dirs.push(source_dir);
            }
        }
        Ok(longest_common_dir(&source_dirs))
    }

    pub(super) async fn reclaim_superseded_intermediates(
        &self,
        output_dir: Option<&Path>,
        file_phases: &[FilePhaseSummary],
    ) -> Result<(), VoomError> {
        if output_dir.is_none() {
            return Ok(());
        }
        let terminal_location = file_phases
            .iter()
            .rev()
            .find_map(|row| row.produced_file_location_id);
        let mut seen = HashSet::new();
        let candidates = self
            .validated_committed_location_ids_for_rows(file_phases)
            .await?
            .into_iter()
            .filter(|location_id| {
                Some(*location_id) != terminal_location && seen.insert(*location_id)
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Ok(());
        }
        for location_id in candidates {
            let Some(location) = self.identity().get_file_location(location_id).await? else {
                continue;
            };
            if location.retired_at.is_some()
                || !matches!(location.address, FileLocationAddress::Rooted { .. })
            {
                continue;
            }
            let canonical = crate::operation_source::resolve_rooted_existing_path(
                self,
                "workflow reclaim",
                &location,
            )
            .await?;
            let staged = self.staged_working_dir(location_id, &canonical).await?;
            if staged.is_none() {
                continue;
            }
            self.reclaim_intermediate_location(&location, &canonical)
                .await?;
        }
        Ok(())
    }

    async fn reclaim_intermediate_location(
        &self,
        location: &voom_store::repo::media::identity::FileLocation,
        path: &Path,
    ) -> Result<(), VoomError> {
        match tokio::fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(VoomError::Config(format!(
                    "reclaim superseded intermediate {}: {error}",
                    path.display()
                )));
            }
        }
        let mut tx =
            begin_write_first(&self.pool, "promotion: reclaim_intermediate_location").await?;
        self.identity()
            .retire_file_location_in_tx(&mut tx, location.id, self.clock().now(), location.epoch)
            .await?;
        commit_tx(tx).await
    }

    pub(super) async fn promotion_location_ids_for_branches(
        &self,
        file_phases: &[FilePhaseSummary],
        branches: &[String],
    ) -> Result<Vec<FileLocationId>, VoomError> {
        let branches = branches.iter().map(String::as_str).collect::<HashSet<_>>();
        let selected_rows = file_phases
            .iter()
            .filter(|row| branches.contains(row.branch_id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let mut location_ids = Vec::new();
        for location_id in self
            .validated_committed_location_ids_for_rows(&selected_rows)
            .await?
        {
            if seen.insert(location_id) {
                location_ids.push(location_id);
            }
        }
        Ok(location_ids)
    }

    /// Validate current paths and preserve skip diagnostics before consulting
    /// historical layout. Fully placed batches need no former staging root.
    async fn resolve_scoped_promotion_tips(
        &self,
        location_ids: &[FileLocationId],
        output_dir: Option<&Path>,
    ) -> Result<Vec<(WorkingDirArtifact, PathBuf, Option<PathBuf>)>, VoomError> {
        let mut tips = Vec::new();
        for artifact in self.working_dir_artifacts(location_ids).await? {
            let mut current = crate::operation_source::resolve_root_relative_promotion_path(
                self,
                "workflow promotion",
                artifact.storage_root_id,
                &artifact.provider_relative_locator,
            )
            .await?;
            let working = match output_dir {
                Some(_) => {
                    self.staged_working_dir(artifact.location_id, &current)
                        .await?
                }
                None => None,
            };
            if working.is_none() {
                current = crate::operation_source::resolve_root_relative_existing_path(
                    self,
                    "workflow promotion",
                    artifact.storage_root_id,
                    &artifact.provider_relative_locator,
                )
                .await?;
                self.warn_if_staged_tip_is_skipped(&artifact, &current)
                    .await;
            }
            tips.push((artifact, current, working));
        }
        Ok(tips)
    }

    /// The working directory of a result that still awaits delivery. A delivered result
    /// is never moved again or reclaimed, whatever its output folders are called.
    async fn staged_working_dir(
        &self,
        location_id: FileLocationId,
        path: &Path,
    ) -> Result<Option<PathBuf>, VoomError> {
        let Some(working) = working_dir(path) else {
            return Ok(None);
        };
        let record = self
            .artifacts()
            .get_commit_record_by_result_location(location_id)
            .await?;
        let placed = record
            .is_some_and(|record| record.placement_state == Some(CommitPlacementState::Placed));
        Ok((!placed).then_some(working))
    }

    /// A sidecar's source directory relative to the working directory it was committed
    /// into, or `None` when the result is not a sidecar. A placed tip no longer matches
    /// its operation directory, so its own immutable terminal target restores that
    /// association without borrowing another artifact's working directory.
    async fn auxiliary_source_dir(
        &self,
        location_id: FileLocationId,
        source_dir: &Path,
        current_working: Option<&Path>,
    ) -> Result<Option<PathBuf>, VoomError> {
        let inside = |working: &Path| Some(source_dir.strip_prefix(working).ok()?.to_path_buf());
        if let Some(working) = current_working {
            return Ok(inside(working));
        }
        let Some(record) = self
            .artifacts()
            .get_commit_record_by_result_location(location_id)
            .await?
        else {
            return Ok(None);
        };
        let original =
            crate::operation_source::resolve_original_promotion_path(self, &record).await?;
        Ok(working_dir(&original).and_then(|working| inside(&working)))
    }

    /// Ordinary workflow inputs use the first version's current live rooted
    /// location, including its existing-file and current-root checks.
    pub(super) async fn asset_source_path(
        &self,
        asset_id: FileAssetId,
    ) -> Result<Option<PathBuf>, VoomError> {
        let Some(location) = self.first_rooted_asset_location(asset_id).await? else {
            return Ok(None);
        };
        crate::operation_source::resolve_rooted_existing_path(self, "workflow source", &location)
            .await
            .map(Some)
    }

    /// Only locations produced by this scoped batch supply immutable sidecar
    /// layout; an input born in an earlier workflow keeps its current path. A missing
    /// recordless original is accepted only when it is the matched candidate
    /// whose destination will receive the bounded historical identity proof.
    async fn scoped_promotion_source(
        &self,
        artifact: &WorkingDirArtifact,
        scoped_location_ids: &[FileLocationId],
        matched_current: Option<&Path>,
    ) -> Result<Option<PromotionSource>, VoomError> {
        let Some(location) = self.first_rooted_asset_location(artifact.asset_id).await? else {
            return Ok(None);
        };
        if scoped_location_ids.contains(&location.id)
            && let Some(record) = self
                .artifacts()
                .get_commit_record_by_result_location(location.id)
                .await?
        {
            return crate::operation_source::resolve_original_promotion_path(self, &record)
                .await
                .map(|path| Some(PromotionSource::Result(path)));
        }
        if location.id == artifact.location_id
            && let Some(current) = matched_current
        {
            return Ok(Some(PromotionSource::Result(current.to_path_buf())));
        }
        crate::operation_source::resolve_rooted_existing_path(self, "workflow source", &location)
            .await
            .map(|path| Some(PromotionSource::Original(path)))
    }

    pub(crate) async fn first_rooted_asset_location(
        &self,
        asset_id: FileAssetId,
    ) -> Result<Option<FileLocation>, VoomError> {
        // A converted file that replaced the original has its title (ADR 0184).
        let version = match self.original_swaps().latest(asset_id).await? {
            Some(swap) if swap.state == OriginalSwapState::Held => swap.converted_version_id,
            _ => {
                let versions = self
                    .identity()
                    .list_file_versions_by_asset(asset_id)
                    .await?;
                let Some(first) = versions.first() else {
                    return Ok(None);
                };
                first.id
            }
        };
        let mut locations = self
            .identity()
            .list_file_locations_by_version(version)
            .await?;
        locations.retain(|location| matches!(location.address, FileLocationAddress::Rooted { .. }));
        let live = locations
            .iter()
            .position(|location| location.retired_at.is_none());
        Ok(match live {
            Some(live) => Some(locations.swap_remove(live)),
            None => locations.into_iter().next(),
        })
    }

    /// Move a terminal artifact into `dest_dir`, repoint its location, and mark
    /// its commit record `placed` in the same transaction (ADR 0103). A result
    /// whose record is not `staged` is refused before any byte moves. It gets the
    /// original's `title`, or keeps its own name without one (ADR 0182).
    async fn promote_artifact(
        &self,
        artifact: &WorkingDirArtifact,
        current: &Path,
        dest_dir: &Path,
        legacy_dest_dir: Option<&Path>,
        title: Option<&OsStr>,
    ) -> Result<(), VoomError> {
        let file_name = current.file_name().ok_or_else(|| {
            VoomError::Internal(format!(
                "terminal artifact path has no file name: {}",
                current.display()
            ))
        })?;
        let source_present = match tokio::fs::symlink_metadata(current).await {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(VoomError::ArtifactUnavailable(format!(
                    "cannot inspect promotion source {}: {error}",
                    current.display()
                )));
            }
        };
        let dest = dest_dir.join(file_name);
        let record = self
            .artifacts()
            .get_commit_record_by_result_location(artifact.location_id)
            .await?;
        if let Some(record) = &record
            && record.placement_state != Some(CommitPlacementState::Staged)
        {
            return Err(VoomError::Conflict(format!(
                "terminal artifact location {} is the result of commit record {} whose \
                 placement is {}; only a staged result is moved to an output root (ADR 0103)",
                artifact.location_id,
                record.id,
                record
                    .placement_state
                    .map_or("unset", CommitPlacementState::as_str),
            )));
        }
        let target = if source_present {
            self.place_result(artifact, current, dest_dir, file_name, title)
                .await?
        } else {
            let target = crate::operation_source::resolve_output_target(
                self,
                "workflow promotion",
                artifact.storage_root_id,
                &dest,
                false,
            )
            .await?;
            reject_same_promotion_entry(current, &target.2, false)?;
            let mut targets = vec![target];
            if let Some(legacy_dir) = legacy_dest_dir {
                let legacy = crate::operation_source::resolve_output_target(
                    self,
                    "workflow historical promotion",
                    artifact.storage_root_id,
                    &legacy_dir.join(file_name),
                    false,
                )
                .await?;
                if !targets.iter().any(|existing| existing.2 == legacy.2) {
                    targets.push(legacy);
                }
            }
            let target = self
                .verify_historical_promotion(artifact.location_id, targets)
                .await?;
            remove_associated_promotion_temp(
                &promotion_temp_path(&target.2, artifact.location_id)?,
                &target.2,
            )
            .await;
            target
        };
        let (target_storage_root_id, target_relative_locator, _) = target;
        let mut tx = begin_write_first(&self.pool, "promotion: promote_artifact").await?;
        self.identity()
            .update_file_location_address_in_tx(
                &mut tx,
                artifact.location_id,
                artifact.epoch,
                target_storage_root_id,
                target_relative_locator,
                self.clock().now(),
            )
            .await?;
        if let Some(record) = record {
            self.artifacts()
                .mark_result_placed_in_tx(&mut tx, record.id)
                .await?;
        }
        commit_tx(tx).await?;
        if source_present {
            remove_promoted_source(current).await;
        }
        Ok(())
    }

    /// Copy a present result into `dest_dir` and return where it is now.
    async fn place_result(
        &self,
        artifact: &WorkingDirArtifact,
        current: &Path,
        dest_dir: &Path,
        file_name: &OsStr,
        title: Option<&OsStr>,
    ) -> Result<PromotionTarget, VoomError> {
        for number in 1_u32.. {
            let name = title.map_or_else(
                || file_name.to_owned(),
                |title| delivered_name(title, number, current.extension()),
            );
            let dest = dest_dir.join(name);
            // A symlink or a folder takes the name too, but is refused as a target.
            if title.is_some()
                && tokio::fs::symlink_metadata(&dest)
                    .await
                    .is_ok_and(|entry| !entry.is_file())
            {
                continue;
            }
            let target = crate::operation_source::resolve_output_target(
                self,
                "workflow promotion",
                artifact.storage_root_id,
                &dest,
                true,
            )
            .await?;
            reject_same_promotion_entry(current, &target.2, true)?;
            if title.is_some()
                && self
                    .belongs_to_another_file(artifact, current, &target)
                    .await?
            {
                continue;
            }
            match move_terminal_artifact(current, &target.2, artifact.location_id).await {
                Ok(_) => return Ok(target),
                // Another file of the run can take the name in the meantime.
                Err(error) => {
                    if title.is_none()
                        || !self
                            .belongs_to_another_file(artifact, current, &target)
                            .await?
                    {
                        return Err(error);
                    }
                }
            }
        }
        Err(VoomError::Conflict(format!(
            "no free name for {} in {}",
            current.display(),
            dest_dir.display()
        )))
    }

    /// Whether a name is taken. A file with the same bytes that no other result owns is
    /// left from an interrupted delivery of this one.
    async fn belongs_to_another_file(
        &self,
        artifact: &WorkingDirArtifact,
        current: &Path,
        (storage_root_id, locator, dest): &PromotionTarget,
    ) -> Result<bool, VoomError> {
        let mut tx = begin_read_only(&self.pool, "promotion: belongs_to_another_file").await?;
        let owner = SqliteIdentityRepo::find_live_file_location_at_in_tx(
            &mut tx,
            *storage_root_id,
            locator,
        )
        .await?;
        commit_tx(tx).await?;
        if owner.is_some_and(|owner| owner.id != artifact.location_id) {
            return Ok(true);
        }
        match tokio::fs::symlink_metadata(dest).await {
            Ok(metadata) if metadata.is_file() => {
                Ok(!files_have_equal_contents(current, dest).await?)
            }
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(VoomError::ArtifactUnavailable(format!(
                "cannot inspect promotion destination {}: {error}",
                dest.display()
            ))),
        }
    }

    /// Bounded historical exception (ADR 0143): remove with owner migration #528.
    async fn verify_historical_promotion(
        &self,
        location_id: FileLocationId,
        targets: Vec<PromotionTarget>,
    ) -> Result<PromotionTarget, VoomError> {
        let location = self
            .identity()
            .get_file_location(location_id)
            .await?
            .ok_or_else(|| {
                VoomError::database(format!("promotion location {location_id} vanished"))
            })?;
        let version = self
            .identity()
            .get_file_version(location.file_version_id)
            .await?
            .ok_or_else(|| {
                VoomError::database(format!(
                    "promotion version {} missing",
                    location.file_version_id
                ))
            })?;
        let checked_paths = targets
            .iter()
            .map(|target| target.2.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let mut matched = None;
        for target in targets {
            let dest = &target.2;
            let metadata = match tokio::fs::symlink_metadata(dest).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(VoomError::ArtifactUnavailable(format!(
                        "cannot inspect historical promotion destination {}: {error}",
                        dest.display()
                    )));
                }
            };
            canonical_existing_file_no_symlink(dest).await?;
            if metadata.len() != version.size_bytes {
                continue;
            }
            // The link count is not checked. Before ADR 0143, promotion linked its
            // temp file to the destination and removed the source before the temp
            // name, so an interrupted run can have left two links here. An extra
            // link is harmless: recovery writes nothing through the destination,
            // and the only name it removes is that temp file.
            let observed = observe_regular_file(dest).await?;
            if observed.size_bytes == version.size_bytes
                && observed.content_hash == version.content_hash
            {
                if matched.is_some() {
                    return Err(VoomError::Conflict(format!(
                        "ambiguous historical promotion identity for location {location_id}, \
                         file version {}; checked [{checked_paths}]",
                        version.id
                    )));
                }
                matched = Some(target);
            }
        }
        matched.ok_or_else(|| {
            VoomError::Conflict(format!(
                "promotion destination identity does not match location {location_id}, \
                 file version {}; checked only [{checked_paths}]; an earlier partial-batch \
                 layout may require manual reconciliation",
                version.id
            ))
        })
    }
}

#[cfg(test)]
#[path = "promotion_test.rs"]
mod tests;
