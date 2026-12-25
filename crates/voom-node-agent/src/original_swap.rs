//! Moves the files when an original is replaced or put back (ADR 0184), and deletes held files
//! (ADR 0185).
//!
//! Which steps are done is read from the files themselves: a task that was stopped at any point
//! is run again from its start and goes on where it was. No step overwrites a file.

use std::collections::HashMap;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rand::rngs::StdRng;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use voom_core::ids::OriginalSwapId;
use voom_core::{StorageRootId, VoomError};
use voom_worker_protocol::{
    HeldFileDeletion, OriginalSwapAction, OriginalSwapReport, OriginalSwapResult, OriginalSwapTask,
    OriginalSwapsOpenRequest, StorageSpaceReport, SwappedFile,
};

use crate::client::{CommitObservedFacts, RetryRequest};
use crate::commit::{
    CommitCoordinatorContext, remove_file_if_exists, rooted_path, shutdown_settlement,
    stream_copy_with_hash, try_observe_regular_file,
};
use crate::runtime::{
    CoordinatorExit, RuntimeFatal, ShutdownKind, centered_jitter, new_key, until_shutdown,
};

/// How long an answer about the free space is waited for.
const SPACE_LIMIT: Duration = Duration::from_secs(5);

/// Replace originals, put them back and delete held files until shutdown.
pub(crate) async fn run_original_swap_coordinator(
    context: CommitCoordinatorContext,
    mut shutdown: watch::Receiver<ShutdownKind>,
    mut schedule_rng: StdRng,
) -> CoordinatorExit {
    let mut space = SpaceReader::default();
    loop {
        if let Err(error) = run_open_tasks(&context, &shutdown, &mut space).await {
            return CoordinatorExit::Fatal(RuntimeFatal::ControlPlane(error));
        }
        let delay = centered_jitter(context.poll_interval, &mut schedule_rng);
        if *shutdown.borrow() == ShutdownKind::Running {
            tokio::select! {
                _ = shutdown.changed() => {}
                () = tokio::time::sleep(delay) => continue,
            }
        }
        let kind = *shutdown.borrow();
        return CoordinatorExit::Shutdown(shutdown_settlement(kind));
    }
}

async fn run_open_tasks(
    context: &CommitCoordinatorContext,
    shutdown: &watch::Receiver<ShutdownKind>,
    space: &mut SpaceReader,
) -> Result<(), VoomError> {
    let roots = context.storage_roots.clone();
    let measured = space.read(SPACE_LIMIT, move || free_space(roots));
    let Some(storage) = until_shutdown(shutdown, measured).await else {
        return Ok(());
    };
    let request = RetryRequest::new(
        new_key("original-swaps-open"),
        &OriginalSwapsOpenRequest {
            node_id: context.node_id,
            incarnation_id: context.incarnation_id,
            storage,
        },
    )?;
    let Some(open) = until_shutdown(shutdown, context.api.open_original_swaps(&request)).await
    else {
        return Ok(());
    };
    let open = open?;
    for task in open.swaps {
        if *shutdown.borrow() != ShutdownKind::Running {
            return Ok(());
        }
        let Some(result) = run_task(context, shutdown, &task).await else {
            return Ok(());
        };
        if let OriginalSwapResult::Stuck(reason) = &result {
            tracing::warn!(
                swap_id = task.swap_id.0,
                reason,
                "replacing an original is stuck"
            );
        }
        report(context, task.swap_id, task.epoch, result).await?;
    }
    if let Some(task) = open.deletion
        && *shutdown.borrow() == ShutdownKind::Running
        && let Some(result) = run_deletion(context, shutdown, &task).await
    {
        report(context, task.swap_id, task.epoch, result).await?;
    }
    Ok(())
}

async fn report(
    context: &CommitCoordinatorContext,
    id: OriginalSwapId,
    epoch: u64,
    result: OriginalSwapResult,
) -> Result<(), VoomError> {
    let report = RetryRequest::new(
        new_key("original-swap-report"),
        &OriginalSwapReport {
            node_id: context.node_id,
            incarnation_id: context.incarnation_id,
            epoch,
            result,
        },
    )?;
    context
        .api
        .report_original_swap(id, &report)
        .await
        .map(|_| ())
}

/// Reads how much storage is free. The storage of one root can take forever to answer, and the other
/// work must go on.
#[derive(Default)]
struct SpaceReader {
    unanswered: Option<JoinHandle<Vec<StorageSpaceReport>>>,
}

impl SpaceReader {
    /// What `measure` finds, or nothing when it takes longer than `limit`. A late answer is dropped,
    /// because it can be from before a file was deleted.
    async fn read(
        &mut self,
        limit: Duration,
        measure: impl FnOnce() -> Vec<StorageSpaceReport> + Send + 'static,
    ) -> Vec<StorageSpaceReport> {
        if self
            .unanswered
            .as_ref()
            .is_some_and(|old| !old.is_finished())
        {
            return Vec::new();
        }
        let running = self.unanswered.insert(tokio::task::spawn_blocking(measure));
        let Ok(measured) = tokio::time::timeout(limit, running).await else {
            tracing::warn!("a storage root does not answer, so no free space is reported");
            return Vec::new();
        };
        self.unanswered = None;
        measured.unwrap_or_else(|error| {
            tracing::warn!(%error, "the free space could not be read");
            Vec::new()
        })
    }
}

/// The storage roots that answer. A file system that does not know its size is left out.
fn free_space(roots: HashMap<u64, PathBuf>) -> Vec<StorageSpaceReport> {
    let measure = |(id, path): (u64, PathBuf)| {
        let space = rustix::fs::statvfs(&path).ok()?;
        (space.f_blocks > 0).then(|| StorageSpaceReport {
            storage_root_id: StorageRootId(id),
            total_bytes: space.f_blocks.saturating_mul(space.f_frsize),
            free_bytes: space.f_bavail.saturating_mul(space.f_frsize),
        })
    };
    roots.into_iter().filter_map(measure).collect()
}

/// `None` when the agent stops before the file was deleted.
async fn run_deletion(
    context: &CommitCoordinatorContext,
    shutdown: &watch::Receiver<ShutdownKind>,
    task: &HeldFileDeletion,
) -> Option<OriginalSwapResult> {
    let resolved = async {
        let at = |locator| rooted_path(&context.storage_roots, task.storage_root_id, locator);
        Ok::<_, VoomError>((
            at(task.held.locator.as_str()).await?,
            at(task.kept.locator.as_str()).await?,
        ))
    };
    let (held, kept) = match resolved.await {
        Ok(paths) => paths,
        Err(error) => return Some(OriginalSwapResult::Unchanged(error.to_string())),
    };
    let files = [
        (&held, facts(&task.held.file)),
        (&kept, facts(&task.kept.file)),
    ];
    // Reading both files takes long and can be done again.
    let checked = until_shutdown(shutdown, check_deletion(&files)).await?;
    let deleted = match checked {
        Ok(true) => delete_held(&held).await.map_err(|error| error.to_string()),
        Ok(false) => Ok(()),
        Err(reason) => Err(reason),
    };
    Some(match deleted {
        Ok(()) => OriginalSwapResult::Done,
        Err(reason) => OriginalSwapResult::Unchanged(reason),
    })
}

/// Whether there is a held file to delete. An error says why it must stay.
async fn check_deletion(
    [(held, held_bytes), (kept, kept_bytes)]: &[(&PathBuf, CommitObservedFacts); 2],
) -> Result<bool, String> {
    if !held
        .components()
        .any(|part| part.as_os_str() == HOLDING_FOLDER)
    {
        return Err(format!("{} is not in a holding folder", held.display()));
    }
    let look = async |path: &Path| stamp(path).await.map_err(|error| error.to_string());
    let before = (look(held).await?, look(kept).await?);
    if before.1.is_none() {
        return Err(format!("{} is missing", kept.display()));
    }
    for (path, bytes) in [(*held, held_bytes), (*kept, kept_bytes)] {
        if path == *held && before.0.is_none() {
            continue;
        }
        let found = observe(path).await.map_err(|error| error.to_string())?;
        if found.as_ref() != Some(bytes) {
            return Err(format!(
                "{} has other content than recorded",
                path.display()
            ));
        }
    }
    if (look(held).await?, look(kept).await?) != before {
        return Err(format!(
            "{} or {} was changed while they were compared",
            held.display(),
            kept.display()
        ));
    }
    Ok(before.0.is_some())
}

/// Delete a held file and the folders that are empty then.
async fn delete_held(held: &Path) -> Result<(), Error> {
    if let Err(error) = tokio::fs::remove_file(held).await
        // A share can report an error for a change that it made.
        && !matches!(stamp(held).await, Ok(None))
    {
        return Err(Error::new(
            error.kind(),
            format!("cannot delete {}: {error}", held.display()),
        ));
    }
    sync_folder(held).await;
    for folder in held.ancestors().skip(1) {
        // A folder that is not empty is not removed.
        if folder.file_name().is_none_or(|name| name == HOLDING_FOLDER)
            || tokio::fs::remove_dir(folder).await.is_err()
        {
            break;
        }
    }
    Ok(())
}

fn facts(file: &SwappedFile) -> CommitObservedFacts {
    CommitObservedFacts {
        size_bytes: file.size_bytes,
        content_hash: file.content_hash.clone(),
    }
}

/// `None` when the agent stops before a file was moved.
async fn run_task(
    context: &CommitCoordinatorContext,
    shutdown: &watch::Receiver<ShutdownKind>,
    task: &OriginalSwapTask,
) -> Option<OriginalSwapResult> {
    let files = match Files::resolve(context, task).await {
        Ok(files) => files,
        // Where the files are is not known.
        Err(error) => return Some(OriginalSwapResult::Stuck(error.to_string())),
    };
    let result = match task.action {
        // The copy takes long and can be made again. The moves are quick and are not interrupted.
        OriginalSwapAction::Replace => match until_shutdown(shutdown, files.prepare()).await? {
            Ok(ready) => files.replace(ready).await,
            Err(failure) => Err(failure),
        },
        OriginalSwapAction::Undo => files.undo().await,
    };
    Some(match result {
        Ok(()) => OriginalSwapResult::Done,
        Err(Failure::Unchanged(reason)) => OriginalSwapResult::Unchanged(reason),
        Err(Failure::Stuck(reason)) => OriginalSwapResult::Stuck(reason),
    })
}

/// Scans leave this folder out.
const HOLDING_FOLDER: &str = ".voom-held";

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// Every file is where it was before the task.
    Unchanged(String),
    Stuck(String),
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err gives the error by value"
)]
fn unchanged(reason: impl ToString) -> Failure {
    Failure::Unchanged(reason.to_string())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err gives the error by value"
)]
fn stuck(reason: impl ToString) -> Failure {
    Failure::Stuck(reason.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ready {
    /// The converted file is complete beside the original.
    Prepared,
    /// The original was moved by an earlier try.
    Moved,
}

/// Gives a file a name that no file has.
type Rename = fn(&Path, &Path) -> Result<(), Error>;

#[derive(Debug)]
struct Files {
    original: PathBuf,
    held: PathBuf,
    /// The converted file before the replacement.
    converted: PathBuf,
    /// The copy of the converted file until it gets its title.
    partial: PathBuf,
    title: PathBuf,
    undone: PathBuf,
    original_bytes: CommitObservedFacts,
    converted_bytes: CommitObservedFacts,
    rename: Rename,
    #[cfg(test)]
    stop: tests::Stop,
}

impl Files {
    async fn resolve(
        context: &CommitCoordinatorContext,
        task: &OriginalSwapTask,
    ) -> Result<Self, VoomError> {
        let at = |root: StorageRootId, locator| rooted_path(&context.storage_roots, root, locator);
        let root = task.storage_root_id;
        let title = at(root, task.title_locator.as_str()).await?;
        Ok(Self {
            original: at(root, task.original_locator.as_str()).await?,
            held: at(root, task.held_locator.as_str()).await?,
            converted: at(task.converted_root_id, task.converted_locator.as_str()).await?,
            partial: title.with_file_name(format!(".voom-swap.{}.partial", task.swap_id.0)),
            title,
            undone: at(root, task.undone_locator.as_str()).await?,
            original_bytes: facts(&task.original),
            converted_bytes: facts(&task.converted),
            rename: rename_to_free_name,
            #[cfg(test)]
            stop: tests::Stop::default(),
        })
    }

    /// Called before every change of a file, so that a test can stop there.
    #[cfg(not(test))]
    #[expect(clippy::unused_self, reason = "a test stops here")]
    fn step(&self) -> std::future::Ready<()> {
        std::future::ready(())
    }

    #[cfg(test)]
    async fn step(&self) {
        self.stop.reached().await;
    }

    /// The converted file was delivered into the original's folder under the title it keeps.
    fn is_in_place(&self) -> bool {
        self.converted == self.title
    }

    /// Check the original and copy the converted file beside it.
    async fn prepare(&self) -> Result<Ready, Failure> {
        self.require_room_in_names().await?;
        if stamp(&self.held).await.map_err(stuck)?.is_some() {
            return Ok(Ready::Moved);
        }
        let Some(before) = stamp(&self.original).await.map_err(stuck)? else {
            // It may be on a storage that is not there.
            return Err(stuck(format!(
                "neither the original {} nor its held file is there",
                self.original.display()
            )));
        };
        let prepared = self.prepare_beside(&before).await;
        if prepared.is_err() {
            self.discard_partial().await;
        }
        prepared.map(|()| Ready::Prepared)
    }

    /// The names in the holding folder are longer than the titles. That folder may not be there yet,
    /// and only a folder that is there tells which names it takes.
    async fn require_room_in_names(&self) -> Result<(), Failure> {
        for path in [&self.held, &self.undone] {
            let Some(name) = path.file_name() else {
                continue;
            };
            if let Err(error) = stamp(&self.original.with_file_name(name)).await
                && error.kind() == ErrorKind::InvalidFilename
            {
                return Err(unchanged(format!(
                    "the title is too long for the holding folder: {error}"
                )));
            }
        }
        Ok(())
    }

    async fn prepare_beside(&self, before: &Stamp) -> Result<(), Failure> {
        let original = self.original.display();
        if before.links > 1 {
            return Err(unchanged(format!(
                "the original {original} has {} names (hard links)",
                before.links
            )));
        }
        if self.title != self.original
            && !self.is_in_place()
            && let Some(other) = stamp(&self.title).await.map_err(unchanged)?
            // `Film.MKV` and `Film.mkv` are one file where the case of letters does not count.
            && other != *before
        {
            return Err(unchanged(format!(
                "another file is already at {}",
                self.title.display()
            )));
        }
        let bytes = observe(&self.original).await.map_err(unchanged)?;
        if bytes.as_ref() != Some(&self.original_bytes) {
            return Err(unchanged(format!(
                "the original {original} has changed since it was scanned"
            )));
        }
        let new = if self.is_in_place() {
            &self.title
        } else {
            self.step().await;
            remove_file_if_exists(&self.partial)
                .await
                .map_err(unchanged)?;
            stream_copy_with_hash(&self.converted, &self.partial)
                .await
                .map_err(unchanged)?;
            &self.partial
        };
        self.step().await;
        take_over_date_and_mode(&self.original, new)
            .await
            .map_err(|error| {
                unchanged(format!("cannot set the date of {}: {error}", new.display()))
            })?;
        if observe(new).await.map_err(unchanged)?.as_ref() != Some(&self.converted_bytes) {
            return Err(unchanged(format!(
                "{} does not have the bytes of the converted file",
                new.display()
            )));
        }
        sync_folder(new).await;
        if stamp(&self.original).await.map_err(unchanged)?.as_ref() != Some(before) {
            return Err(unchanged(format!(
                "the original {original} was changed while the converted file was copied"
            )));
        }
        Ok(())
    }

    async fn replace(&self, ready: Ready) -> Result<(), Failure> {
        match ready {
            Ready::Prepared => self.hold_original().await?,
            Ready::Moved => self.check_held().await?,
        }
        if self.is_in_place() {
            return match ready {
                Ready::Prepared => Ok(()),
                Ready::Moved => self.require(&self.title, &self.converted_bytes).await,
            };
        }
        finish_move(&self.partial, &self.title)
            .await
            .map_err(stuck)?;
        if stamp(&self.partial).await.map_err(stuck)?.is_some() {
            if ready == Ready::Moved {
                self.require(&self.partial, &self.converted_bytes).await?;
            }
            self.step().await;
            if let Err(error) = move_file(self.rename, &self.partial, &self.title).await {
                return Err(self.put_original_back(&error).await);
            }
        } else {
            self.require(&self.title, &self.converted_bytes).await?;
        }
        self.remove_converted().await;
        Ok(())
    }

    async fn hold_original(&self) -> Result<(), Failure> {
        self.step().await;
        let moved = async {
            create_folders(&self.held).await?;
            move_file(self.rename, &self.original, &self.held).await
        }
        .await;
        let Err(error) = moved else {
            return Ok(());
        };
        let reason = format!(
            "cannot move the original {} to the holding folder: {error}",
            self.original.display()
        );
        if !matches!(stamp(&self.held).await, Ok(None)) {
            return Err(stuck(reason));
        }
        self.discard_partial().await;
        Err(unchanged(reason))
    }

    /// The original was moved by an earlier try.
    async fn check_held(&self) -> Result<(), Failure> {
        finish_move(&self.original, &self.held)
            .await
            .map_err(stuck)?;
        self.require(&self.held, &self.original_bytes).await?;
        if self.is_other_file_at_original().await.map_err(stuck)? {
            return Err(stuck(format!(
                "a new file is at {}, the original is at {}",
                self.original.display(),
                self.held.display()
            )));
        }
        Ok(())
    }

    async fn put_original_back(&self, cause: &Error) -> Failure {
        let reason = format!(
            "cannot give the converted file the title {}: {cause}",
            self.title.display()
        );
        if may_have_both_names(&self.partial, &self.title).await {
            return Failure::Stuck(reason);
        }
        self.step().await;
        match move_file(self.rename, &self.held, &self.original).await {
            Ok(()) => {
                self.discard_partial().await;
                Failure::Unchanged(reason)
            }
            Err(error) => Failure::Stuck(format!(
                "{reason}; the original stays at {}: {error}",
                self.held.display()
            )),
        }
    }

    /// The converted file has its place now. Its former copy goes, unless it was changed.
    async fn remove_converted(&self) {
        self.step().await;
        let removed = async {
            if observe(&self.converted).await?.as_ref() == Some(&self.converted_bytes) {
                remove_file_if_exists(&self.converted).await?;
            }
            Ok::<_, VoomError>(())
        };
        if let Err(error) = removed.await {
            tracing::warn!(path = %self.converted.display(), %error, "a converted file stays");
        }
    }

    async fn discard_partial(&self) {
        self.step().await;
        if let Err(error) = remove_file_if_exists(&self.partial).await {
            tracing::warn!(path = %self.partial.display(), %error, "a partial copy stays");
        }
    }

    /// Put the original back. The converted file is held instead, whatever happened to it.
    async fn undo(&self) -> Result<(), Failure> {
        finish_move(&self.held, &self.original)
            .await
            .map_err(stuck)?;
        finish_move(&self.title, &self.undone)
            .await
            .map_err(stuck)?;
        if stamp(&self.held).await.map_err(stuck)?.is_none() {
            let found = observe(&self.original).await.map_err(stuck)?;
            if found.as_ref() != Some(&self.original_bytes) {
                let reason = format!("the held original {} is missing", self.held.display());
                let is_undone = stamp(&self.undone).await.map_err(stuck)?.is_some();
                let is_other = found.is_some() && self.original != self.title;
                // Without any of the files the storage may not be there.
                let is_gone = found.is_none() && stamp(&self.title).await.map_err(stuck)?.is_none();
                return Err(if is_undone || is_other || is_gone {
                    stuck(reason)
                } else {
                    unchanged(reason)
                });
            }
            self.discard_partial().await;
            // A replacement can get stuck before it moves a file that was delivered here.
            if self.is_in_place() {
                self.set_converted_aside().await?;
            }
            return Ok(());
        }
        let mut aside = stamp(&self.undone).await.map_err(stuck)?.is_some();
        let failure = |reason: String| {
            if aside {
                stuck(reason)
            } else {
                unchanged(reason)
            }
        };
        match observe(&self.held).await {
            Ok(Some(bytes)) if bytes == self.original_bytes => {}
            Ok(_) => {
                return Err(failure(format!(
                    "the held original {} has changed",
                    self.held.display()
                )));
            }
            Err(error) => return Err(failure(error.to_string())),
        }
        if self.is_other_file_at_original().await.map_err(stuck)? {
            return Err(failure(format!(
                "another file is already at {}",
                self.original.display()
            )));
        }
        if !aside {
            aside = self.set_converted_aside().await?;
        }
        self.step().await;
        let Err(error) = move_file(self.rename, &self.held, &self.original).await else {
            // A replacement that got stuck can have left it.
            self.discard_partial().await;
            return Ok(());
        };
        let reason = format!(
            "cannot move the original back to {}: {error}",
            self.original.display()
        );
        if may_have_both_names(&self.held, &self.original).await {
            return Err(stuck(reason));
        }
        if aside {
            self.step().await;
            if let Err(error) = move_file(self.rename, &self.undone, &self.title).await {
                return Err(stuck(format!(
                    "{reason}; the converted file stays at {}: {error}",
                    self.undone.display()
                )));
            }
        }
        Err(unchanged(reason))
    }

    /// Returns whether there was a file to move.
    async fn set_converted_aside(&self) -> Result<bool, Failure> {
        if stamp(&self.title).await.map_err(unchanged)?.is_none()
            || stamp(&self.undone).await.map_err(unchanged)?.is_some()
        {
            return Ok(false);
        }
        self.step().await;
        let moved = async {
            create_folders(&self.undone).await?;
            move_file(self.rename, &self.title, &self.undone).await
        };
        let Err(error) = moved.await else {
            return Ok(true);
        };
        let reason = format!(
            "cannot move the converted file {}: {error}",
            self.title.display()
        );
        Err(if may_have_both_names(&self.title, &self.undone).await {
            stuck(reason)
        } else {
            unchanged(reason)
        })
    }

    async fn is_other_file_at_original(&self) -> Result<bool, Error> {
        let found = stamp(&self.original).await?;
        Ok(found.is_some() && self.original != self.title && found != stamp(&self.title).await?)
    }

    async fn require(&self, path: &Path, bytes: &CommitObservedFacts) -> Result<(), Failure> {
        match observe(path).await {
            Ok(Some(found)) if found == *bytes => Ok(()),
            Ok(Some(_)) => Err(stuck(format!("{} has other content", path.display()))),
            Ok(None) => Err(stuck(format!("{} is missing", path.display()))),
            Err(error) => Err(stuck(error)),
        }
    }
}

async fn observe(path: &Path) -> Result<Option<CommitObservedFacts>, VoomError> {
    try_observe_regular_file(path).await
}

/// What shows that a file is still the same one without reading it.
#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    links: u64,
    size: u64,
    modified: SystemTime,
}

async fn stamp(path: &Path) -> Result<Option<Stamp>, Error> {
    use std::os::unix::fs::MetadataExt;

    let named = |error: Error| Error::new(error.kind(), format!("{}: {error}", path.display()));
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(named(error)),
    };
    Ok(Some(Stamp {
        device: metadata.dev(),
        inode: metadata.ino(),
        links: metadata.nlink(),
        size: metadata.len(),
        modified: metadata.modified().map_err(named)?,
    }))
}

/// After an error: whether the file may have its new name beside the old one. Neither name may
/// be removed then, because an error does not say what a share did.
async fn may_have_both_names(from: &Path, to: &Path) -> bool {
    match (stamp(from).await, stamp(to).await) {
        (Ok(old), Ok(new)) => new.is_some() && new == old,
        _ => true,
    }
}

/// Move a file to a name that no file has, and write the change out.
async fn move_file(rename: Rename, from: &Path, to: &Path) -> Result<(), Error> {
    let before = stamp(from).await?;
    let (source, target) = (from.to_owned(), to.to_owned());
    let moved = tokio::task::spawn_blocking(move || rename(&source, &target))
        .await
        .map_err(Error::other)?;
    if let Err(error) = moved {
        // A share can report an error for a change that it made.
        let bytes = |stamp: Option<Stamp>| stamp.map(|stamp| (stamp.size, stamp.modified));
        let old_is_gone = matches!(stamp(from).await, Ok(None));
        let new = bytes(stamp(to).await.ok().flatten());
        if !old_is_gone || new.is_none() || new != bytes(before) {
            return Err(error);
        }
    }
    sync_folder(to).await;
    sync_folder(from).await;
    Ok(())
}

fn rename_to_free_name(from: &Path, to: &Path) -> Result<(), Error> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;

    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        // Not every file system can do it.
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => link_to_free_name(from, to),
        renamed => Ok(renamed?),
    }
}

/// For a moment the file has both names, and after an error it can keep them. [`finish_move`]
/// completes such a move.
fn link_to_free_name(from: &Path, to: &Path) -> Result<(), Error> {
    std::fs::hard_link(from, to)?;
    std::fs::remove_file(from)
}

/// Complete a move that stopped while the file had both names.
async fn finish_move(from: &Path, to: &Path) -> Result<(), Error> {
    if let (Some(old), Some(new)) = (stamp(from).await?, stamp(to).await?)
        && from != to
        && old == new
        && old.links > 1
    {
        tokio::fs::remove_file(from).await?;
        sync_folder(from).await;
    }
    Ok(())
}

async fn create_folders(file: &Path) -> Result<(), Error> {
    let Some(folder) = file.parent() else {
        return Ok(());
    };
    let new = folder.ancestors().take_while(|path| !path.exists());
    let new: Vec<_> = new.map(Path::to_path_buf).collect();
    tokio::fs::create_dir_all(folder).await?;
    for folder in &new {
        sync_folder(folder).await;
    }
    Ok(())
}

/// Write out the folder of `path`. Not every file system can do it; the files themselves are
/// written out before they are moved, so none is lost.
async fn sync_folder(path: &Path) {
    let Some(folder) = path.parent() else {
        return;
    };
    let synced = async { tokio::fs::File::open(folder).await?.sync_all().await };
    if let Err(error) = synced.await {
        tracing::debug!(folder = %folder.display(), %error, "a folder was not written out");
    }
}

async fn take_over_date_and_mode(from: &Path, to: &Path) -> Result<(), Error> {
    let metadata = tokio::fs::metadata(from).await?;
    let modified = metadata.modified()?;
    let file = tokio::fs::File::open(to).await?.into_std().await;
    tokio::task::spawn_blocking(move || {
        file.set_permissions(metadata.permissions())?;
        file.set_modified(modified)?;
        file.sync_all()
    })
    .await
    .map_err(Error::other)?
}

#[cfg(test)]
#[path = "original_swap_test.rs"]
mod tests;
