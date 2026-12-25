use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::Notify;

use super::*;

/// Stops a task for ever before its change number `at`, as if the agent was killed there.
#[derive(Debug, Clone, Default)]
pub(super) struct Stop {
    at: Option<usize>,
    count: Arc<AtomicUsize>,
    stopped: Arc<Notify>,
}

impl Stop {
    pub(super) async fn reached(&self) {
        if self.at == Some(self.count.fetch_add(1, Ordering::SeqCst)) {
            self.stopped.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

const ORIGINAL: &str = "the original";
const CONVERTED: &str = "converted";
const HELD: &str = ".voom-held/films/Film.mp4.7.voom-held";
const UNDONE: &str = ".voom-held/films/Film.mkv.7.new.voom-held";

struct Library {
    folder: TempDir,
    original: &'static str,
    converted: &'static str,
}

fn bytes(content: &str) -> CommitObservedFacts {
    CommitObservedFacts {
        size_bytes: content.len() as u64,
        content_hash: format!("blake3:{}", blake3::hash(content.as_bytes()).to_hex()),
    }
}

/// How a task ended: `None` when it was stopped.
type Ended = Option<Result<(), Failure>>;

impl Library {
    fn new(original: &'static str, converted: &'static str) -> Self {
        let library = Self {
            folder: TempDir::new().unwrap(),
            original,
            converted,
        };
        library.write(original, ORIGINAL);
        library.write(converted, CONVERTED);
        let date = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let file = std::fs::File::open(library.path(original)).unwrap();
        file.set_modified(date).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o640))
            .unwrap();
        library
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn task(&self, stop: Stop) -> Files {
        Files {
            original: self.path(self.original),
            held: self.path(HELD),
            converted: self.path(self.converted),
            partial: self.path("films/.voom-swap.7.partial"),
            title: self.path("films/Film.mkv"),
            undone: self.path(UNDONE),
            original_bytes: bytes(ORIGINAL),
            converted_bytes: bytes(CONVERTED),
            rename: rename_to_free_name,
            stop,
        }
    }

    async fn run(&self, action: OriginalSwapAction, at: Option<usize>) -> Ended {
        let stop = Stop {
            at,
            ..Stop::default()
        };
        let stopped = Arc::clone(&stop.stopped);
        let files = self.task(stop);
        tokio::select! {
            result = carry_out(&files, action) => Some(result),
            () = stopped.notified() => None,
        }
    }

    /// Runs a task on a storage that moves files with `rename`.
    async fn run_with(&self, action: OriginalSwapAction, rename: Rename) -> Result<(), Failure> {
        let mut files = self.task(Stop::default());
        files.rename = rename;
        carry_out(&files, action).await
    }

    async fn replace(&self) -> Result<(), Failure> {
        self.run(OriginalSwapAction::Replace, None).await.unwrap()
    }

    async fn undo(&self) -> Result<(), Failure> {
        self.run(OriginalSwapAction::Undo, None).await.unwrap()
    }

    /// Every file and its content.
    fn files(&self) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.folder.path().to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let name = path.strip_prefix(self.folder.path()).unwrap();
                    let content = std::fs::read_to_string(&path).unwrap();
                    files.insert(name.to_string_lossy().into_owned(), content);
                }
            }
        }
        files
    }

    fn has(&self, content: &str) -> bool {
        self.files().values().any(|found| found == content)
    }

    fn assert_files(&self, expected: &[(&str, &str)]) {
        let expected = expected
            .iter()
            .map(|(name, content)| ((*name).to_owned(), (*content).to_owned()))
            .collect();
        assert_eq!(self.files(), expected);
    }
}

async fn carry_out(files: &Files, action: OriginalSwapAction) -> Result<(), Failure> {
    match action {
        OriginalSwapAction::Replace => {
            let ready = files.prepare().await?;
            files.replace(ready).await
        }
        OriginalSwapAction::Undo => files.undo().await,
    }
}

fn is_between(from: &Path, to: &Path, ends: [&str; 2]) -> bool {
    let has = |path: &Path, end: &str| path.to_string_lossy().ends_with(end);
    has(from, ends[0]) && has(to, ends[1])
}

/// Another ending, the same title, and a converted file already beside its original.
const LAYOUTS: [(&str, &str); 3] = [
    ("films/Film.mp4", "output/Film.mkv"),
    ("films/Film.mkv", "output/Film.mkv"),
    ("films/Film.mp4", "films/Film.mkv"),
];

#[tokio::test]
async fn the_converted_file_takes_the_place_date_and_mode_of_the_original() {
    for (original, converted) in LAYOUTS {
        let library = Library::new(original, converted);
        let date = std::fs::metadata(library.path(original)).unwrap();
        let date = date.modified().unwrap();

        library.replace().await.unwrap();

        library.assert_files(&[(HELD, ORIGINAL), ("films/Film.mkv", CONVERTED)]);
        for name in [HELD, "films/Film.mkv"] {
            let metadata = std::fs::metadata(library.path(name)).unwrap();
            assert_eq!(metadata.modified().unwrap(), date);
            assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
        }
        // A report that got lost makes the agent run the task again.
        library.replace().await.unwrap();
        library.assert_files(&[(HELD, ORIGINAL), ("films/Film.mkv", CONVERTED)]);

        library.undo().await.unwrap();
        library.assert_files(&[(UNDONE, CONVERTED), (original, ORIGINAL)]);
        library.undo().await.unwrap();
        library.assert_files(&[(UNDONE, CONVERTED), (original, ORIGINAL)]);
    }
}

#[tokio::test]
async fn a_task_stopped_before_any_change_is_finished_by_the_next_try() {
    for (original, converted) in LAYOUTS {
        let mut stops = [0, 0];
        for (action, stops) in [OriginalSwapAction::Replace, OriginalSwapAction::Undo]
            .into_iter()
            .zip(&mut stops)
        {
            for at in 0.. {
                let library = Library::new(original, converted);
                if action == OriginalSwapAction::Undo {
                    library.replace().await.unwrap();
                }
                let ended = library.run(action, Some(at)).await;
                assert!(library.has(ORIGINAL) && library.has(CONVERTED));
                if let Some(result) = ended {
                    result.unwrap();
                    break;
                }
                *stops += 1;

                // The second try can be stopped as well.
                for again in 0..=at {
                    library.run(action, Some(again)).await;
                    assert!(library.has(ORIGINAL) && library.has(CONVERTED));
                }
                library.run(action, None).await.unwrap().unwrap();

                match action {
                    OriginalSwapAction::Replace => {
                        library.assert_files(&[(HELD, ORIGINAL), ("films/Film.mkv", CONVERTED)]);
                    }
                    OriginalSwapAction::Undo => {
                        library.assert_files(&[(UNDONE, CONVERTED), (original, ORIGINAL)]);
                    }
                }
            }
        }
        let in_place = converted == "films/Film.mkv";
        assert_eq!(stops, [if in_place { 2 } else { 5 }, 3]);
    }
}

#[tokio::test]
async fn a_move_that_stopped_while_the_file_had_two_names_is_finished() {
    for (original, converted) in LAYOUTS {
        let library = Library::new(original, converted);
        std::fs::create_dir_all(library.path(HELD).parent().unwrap()).unwrap();
        let link = |from: &str, to: &str| {
            std::fs::hard_link(library.path(from), library.path(to)).unwrap();
        };
        // The copy is complete when the original is moved.
        let partial = "films/.voom-swap.7.partial";
        if converted != "films/Film.mkv" {
            library.write(partial, CONVERTED);
        }
        link(original, HELD);
        library.replace().await.unwrap();
        library.assert_files(&[(HELD, ORIGINAL), ("films/Film.mkv", CONVERTED)]);

        if converted != "films/Film.mkv" {
            link("films/Film.mkv", partial);
        }
        library.replace().await.unwrap();
        library.assert_files(&[(HELD, ORIGINAL), ("films/Film.mkv", CONVERTED)]);

        link("films/Film.mkv", UNDONE);
        library.undo().await.unwrap();
        library.assert_files(&[(UNDONE, CONVERTED), (original, ORIGINAL)]);

        link(original, HELD);
        library.undo().await.unwrap();
        library.assert_files(&[(UNDONE, CONVERTED), (original, ORIGINAL)]);
    }
}

#[test]
fn both_ways_to_move_a_file_never_overwrite_one() {
    for move_file in [rename_to_free_name, link_to_free_name] {
        let library = Library::new("a", "b");
        let (a, b, c) = (library.path("a"), library.path("b"), library.path("c"));

        let error = move_file(&a, &b).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        library.assert_files(&[("a", ORIGINAL), ("b", CONVERTED)]);

        move_file(&a, &c).unwrap();
        library.assert_files(&[("b", CONVERTED), ("c", ORIGINAL)]);
    }
}

#[tokio::test]
async fn an_original_that_cannot_be_replaced_stays_untouched() {
    type Change = fn(&Library);
    let cases: [(&str, Change); 5] = [
        ("another file is already at", |library| {
            library.write("films/Film.mkv", "another film");
        }),
        ("has 2 names", |library| {
            let (from, to) = (library.path("films/Film.mp4"), library.path("other.mp4"));
            std::fs::hard_link(from, to).unwrap();
        }),
        ("has changed since it was scanned", |library| {
            library.write("films/Film.mp4", "THE ORIGINAL");
        }),
        ("does not have the bytes of the converted file", |library| {
            library.write("output/Film.mkv", "damaged");
        }),
        ("to the holding folder", |library| {
            library.write(".voom-held", "a file");
        }),
    ];
    for (reason, change) in cases {
        let library = Library::new("films/Film.mp4", "output/Film.mkv");
        change(&library);
        let before = library.files();

        let result = library.replace().await;

        let Err(Failure::Unchanged(found)) = result else {
            unreachable!("{reason}: {result:?}");
        };
        assert!(found.contains(reason), "{found}");
        assert_eq!(library.files(), before);
    }
}

#[tokio::test]
async fn a_title_taken_at_the_last_moment_brings_the_original_back() {
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    let files = library.task(Stop::default());
    let ready = files.prepare().await.unwrap();
    library.write("films/Film.mkv", "another film");

    let result = files.replace(ready).await;

    assert!(matches!(result, Err(Failure::Unchanged(_))), "{result:?}");
    library.assert_files(&[
        ("films/Film.mkv", "another film"),
        ("films/Film.mp4", ORIGINAL),
        ("output/Film.mkv", CONVERTED),
    ]);
}

#[tokio::test]
async fn files_that_do_not_fit_the_task_are_reported_and_left_alone() {
    type Change = fn(&Library);
    let remove = |library: &Library, name: &str| {
        std::fs::remove_file(library.path(name)).unwrap();
    };
    let cases: [(OriginalSwapAction, &str, Change); 5] = [
        (
            OriginalSwapAction::Replace,
            "neither the original",
            |library| {
                std::fs::remove_file(library.path(HELD)).unwrap();
            },
        ),
        (
            OriginalSwapAction::Replace,
            "has other content",
            |library| {
                library.write(HELD, "damaged");
            },
        ),
        (OriginalSwapAction::Replace, "a new file is at", |library| {
            library.write("films/Film.mp4", "a new film");
        }),
        (OriginalSwapAction::Undo, "is missing", |library| {
            std::fs::rename(library.path(HELD), library.path(UNDONE)).unwrap();
        }),
        (OriginalSwapAction::Undo, "is missing", |library| {
            std::fs::rename(library.path(HELD), library.path("films/Film.mp4")).unwrap();
            library.write("films/Film.mp4", "a new film");
        }),
    ];
    for (action, reason, change) in cases {
        let library = Library::new("films/Film.mp4", "output/Film.mkv");
        library.replace().await.unwrap();
        change(&library);
        let before = library.files();

        let result = library.run(action, None).await.unwrap();

        let Err(Failure::Stuck(found)) = result else {
            unreachable!("{reason}: {result:?}");
        };
        assert!(found.contains(reason), "{found}");
        assert_eq!(library.files(), before);
    }

    // The converted file is gone or edited: the original still comes back.
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    library.replace().await.unwrap();
    remove(&library, "films/Film.mkv");
    library.undo().await.unwrap();
    library.assert_files(&[("films/Film.mp4", ORIGINAL)]);
    let library = Library::new("films/Film.mkv", "output/Film.mkv");
    library.replace().await.unwrap();
    library.write("films/Film.mkv", "edited");
    library.undo().await.unwrap();
    library.assert_files(&[(UNDONE, "edited"), ("films/Film.mkv", ORIGINAL)]);
}

#[tokio::test]
async fn an_original_is_not_put_back_over_another_file_or_when_it_is_damaged() {
    for (name, reason) in [
        ("films/Film.mp4", "another file is already at"),
        (HELD, "has changed"),
    ] {
        let library = Library::new("films/Film.mp4", "output/Film.mkv");
        library.replace().await.unwrap();
        library.write(name, "something else");
        let before = library.files();

        let result = library.undo().await;

        let Err(Failure::Unchanged(found)) = result else {
            unreachable!("{result:?}");
        };
        assert!(found.contains(reason), "{found}");
        assert_eq!(library.files(), before);
    }
}

#[tokio::test]
async fn an_undo_without_the_held_original_changes_nothing() {
    for original in ["films/Film.mp4", "films/Film.mkv"] {
        let library = Library::new(original, "output/Film.mkv");
        library.replace().await.unwrap();
        std::fs::remove_file(library.path(HELD)).unwrap();

        let result = library.undo().await;

        let Err(Failure::Unchanged(found)) = result else {
            unreachable!("{result:?}");
        };
        assert!(found.contains("is missing"), "{found}");
        library.assert_files(&[("films/Film.mkv", CONVERTED)]);
    }
}

#[tokio::test]
async fn undoing_a_replacement_that_got_stuck_leaves_no_partial_copy() {
    for (original, converted) in LAYOUTS {
        let library = Library::new(original, converted);
        let before = library.files();
        // Stops when the original is held and the converted file has no title yet.
        let mut at = 0;
        while library.path(original).exists() {
            let ended = library.run(OriginalSwapAction::Replace, Some(at)).await;
            at += 1;
            if ended.is_some() {
                break;
            }
        }
        assert!(library.path(HELD).exists());

        library.undo().await.unwrap();

        let files = library.files();
        assert!(
            files.keys().all(|name| !name.ends_with(".partial")),
            "{files:?}"
        );
        assert_eq!(files.get(original), before.get(original));
        assert!(library.has(CONVERTED));
    }
}

#[tokio::test]
async fn a_delivered_file_that_somebody_edited_meanwhile_is_not_removed() {
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    let files = library.task(Stop::default());
    let ready = files.prepare().await.unwrap();
    library.write("output/Film.mkv", "edited");

    files.replace(ready).await.unwrap();

    library.assert_files(&[
        (HELD, ORIGINAL),
        ("films/Film.mkv", CONVERTED),
        ("output/Film.mkv", "edited"),
    ]);
}

#[tokio::test]
async fn a_move_that_reports_an_error_but_was_made_counts() {
    for (original, converted) in LAYOUTS {
        let library = Library::new(original, converted);
        let rename: Rename = |from, to| {
            rename_to_free_name(from, to)?;
            Err(Error::other("no answer"))
        };
        let replaced = library.run_with(OriginalSwapAction::Replace, rename).await;
        assert_eq!(replaced, Ok(()));
        library.assert_files(&[(HELD, ORIGINAL), ("films/Film.mkv", CONVERTED)]);
        let undone = library.run_with(OriginalSwapAction::Undo, rename).await;
        assert_eq!(undone, Ok(()));
        library.assert_files(&[(UNDONE, CONVERTED), (original, ORIGINAL)]);
    }

    // A file that is gone while another one has the new name was not moved.
    let library = Library::new("a", "b");
    let rename: Rename = |from, _| {
        std::fs::remove_file(from)?;
        Err(Error::other("no answer"))
    };
    let moved = move_file(rename, &library.path("a"), &library.path("b")).await;
    assert!(moved.is_err());
}

#[tokio::test]
async fn a_file_that_kept_both_names_is_never_removed() {
    // The new name was given, and the answer to the removal of the old one is an error.
    let cases: [(OriginalSwapAction, Rename); 4] = [
        (OriginalSwapAction::Replace, |from, to| {
            link_only(from, to, [".mp4", ".mp4.7.voom-held"])
        }),
        (OriginalSwapAction::Replace, |from, to| {
            link_only(from, to, [".partial", ".mkv"])
        }),
        (OriginalSwapAction::Undo, |from, to| {
            link_only(from, to, [".mkv", ".new.voom-held"])
        }),
        (OriginalSwapAction::Undo, |from, to| {
            link_only(from, to, [".mp4.7.voom-held", ".mp4"])
        }),
    ];
    for (index, (action, rename)) in cases.into_iter().enumerate() {
        let library = Library::new("films/Film.mp4", "output/Film.mkv");
        if action == OriginalSwapAction::Undo {
            library.replace().await.unwrap();
        }
        let result = library.run_with(action, rename).await;
        assert!(
            matches!(result, Err(Failure::Stuck(_))),
            "{index}: {result:?}"
        );
        assert!(library.has(ORIGINAL) && library.has(CONVERTED), "{index}");

        library.run(action, None).await.unwrap().unwrap();
        match action {
            OriginalSwapAction::Replace => {
                library.assert_files(&[(HELD, ORIGINAL), ("films/Film.mkv", CONVERTED)]);
            }
            OriginalSwapAction::Undo => {
                library.assert_files(&[(UNDONE, CONVERTED), ("films/Film.mp4", ORIGINAL)]);
            }
        }
    }
}

fn link_only(from: &Path, to: &Path, ends: [&str; 2]) -> Result<(), Error> {
    if !is_between(from, to, ends) {
        return rename_to_free_name(from, to);
    }
    std::fs::hard_link(from, to)?;
    Err(Error::other("cannot remove the first name"))
}

#[tokio::test]
async fn an_undo_that_cannot_move_the_original_brings_the_converted_file_back() {
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    library.replace().await.unwrap();
    let before = library.files();
    let original_stays: Rename = |from, to| {
        if is_between(from, to, [".mp4.7.voom-held", ".mp4"]) {
            return Err(Error::other("refused"));
        }
        rename_to_free_name(from, to)
    };
    let result = library
        .run_with(OriginalSwapAction::Undo, original_stays)
        .await;
    assert!(matches!(result, Err(Failure::Unchanged(_))), "{result:?}");
    assert_eq!(library.files(), before);

    let nothing_leaves: Rename = |from, to| {
        if is_between(from, to, [".voom-held", ""]) {
            return Err(Error::other("refused"));
        }
        rename_to_free_name(from, to)
    };
    let result = library
        .run_with(OriginalSwapAction::Undo, nothing_leaves)
        .await;
    assert!(matches!(result, Err(Failure::Stuck(_))), "{result:?}");
    library.assert_files(&[(HELD, ORIGINAL), (UNDONE, CONVERTED)]);
    library.undo().await.unwrap();
    library.assert_files(&[(UNDONE, CONVERTED), ("films/Film.mp4", ORIGINAL)]);
}

#[tokio::test]
async fn a_name_without_room_for_the_holding_folder_is_refused() {
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    let before = library.files();
    let long = library.path(&format!(".voom-held/{}.7.voom-held", "x".repeat(250)));
    let changes: [fn(&mut Files, PathBuf); 2] = [
        |files, long| files.held = long,
        |files, long| files.undone = long,
    ];
    for change in changes {
        let mut files = library.task(Stop::default());
        change(&mut files, long.clone());
        let result = files.prepare().await;
        assert!(matches!(result, Err(Failure::Unchanged(_))), "{result:?}");
        assert_eq!(library.files(), before);
    }
}

#[tokio::test]
async fn an_undo_before_anything_moved_holds_a_file_delivered_beside_its_original() {
    let library = Library::new("films/Film.mp4", "films/Film.mkv");
    for _ in 0..2 {
        library.undo().await.unwrap();
        library.assert_files(&[(UNDONE, CONVERTED), ("films/Film.mp4", ORIGINAL)]);
    }
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    library.undo().await.unwrap();
    library.assert_files(&[("films/Film.mp4", ORIGINAL), ("output/Film.mkv", CONVERTED)]);
}

impl Library {
    /// Deletes the held file `held` while `kept` stays, which are to have these contents.
    async fn delete(
        &self,
        (held, held_content): (&str, &str),
        (kept, kept_content): (&str, &str),
    ) -> Result<bool, String> {
        let (held, kept) = (self.path(held), self.path(kept));
        let files = [(&held, bytes(held_content)), (&kept, bytes(kept_content))];
        let is_there = check_deletion(&files).await?;
        if is_there {
            delete_held(&held)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(is_there)
    }
}

const TITLE: &str = "films/Film.mkv";

#[tokio::test]
async fn a_held_original_is_deleted_while_its_converted_file_is_whole() {
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    library.replace().await.unwrap();
    library.write(".voom-held/other/Else.mp4.8.voom-held", "else");
    let (held, kept) = ((HELD, ORIGINAL), (TITLE, CONVERTED));

    let refused = [
        ((HELD, "another"), kept, "Film.mp4.7.voom-held has other"),
        (held, (TITLE, "Converted"), "Film.mkv has other content"),
        (held, ("films/No.mkv", CONVERTED), "No.mkv is missing"),
        (kept, held, "is not in a holding folder"),
    ];
    let before = library.files();
    for (held, kept, why) in refused {
        let reason = library.delete(held, kept).await.unwrap_err();
        assert!(reason.contains(why), "{reason}");
        assert_eq!(library.files(), before);
    }

    assert_eq!(library.delete(held, kept).await, Ok(true));
    library.assert_files(&[
        (TITLE, CONVERTED),
        (".voom-held/other/Else.mp4.8.voom-held", "else"),
    ]);
    assert!(!library.path(".voom-held/films").exists());
    // Somebody else, or an earlier try, deleted it.
    assert_eq!(library.delete(held, kept).await, Ok(false));
    let reason = library.delete(held, ("films/No.mkv", CONVERTED)).await;
    assert!(reason.is_err());

    library
        .delete((".voom-held/other/Else.mp4.8.voom-held", "else"), kept)
        .await
        .unwrap();
    assert!(library.path(".voom-held").exists());
}

#[tokio::test]
async fn an_undo_without_any_file_does_not_say_that_nothing_changed() {
    let library = Library::new("films/Film.mp4", "output/Film.mkv");
    library.replace().await.unwrap();
    std::fs::remove_file(library.path(HELD)).unwrap();
    assert!(matches!(library.undo().await, Err(Failure::Unchanged(_))));
    std::fs::remove_file(library.path(TITLE)).unwrap();
    assert!(matches!(library.undo().await, Err(Failure::Stuck(_))));
}

/// A share that is gone can keep the question without an answer.
#[tokio::test]
async fn an_answer_about_space_is_not_waited_for_long() {
    let answer = |free_bytes| {
        vec![StorageSpaceReport {
            storage_root_id: StorageRootId(3),
            total_bytes: 9,
            free_bytes,
        }]
    };
    let short = Duration::from_millis(20);
    let long = Duration::from_mins(1);
    let mut space = SpaceReader::default();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let hangs = move || {
        wait.recv().unwrap();
        answer(1)
    };
    let first = tokio::time::timeout(Duration::from_secs(5), space.read(short, hangs));
    assert_eq!(first.await.unwrap(), []);
    // Only one question is open at a time.
    assert_eq!(space.read(long, move || answer(2)).await, []);
    release.send(()).unwrap();
    while !space.unanswered.as_ref().unwrap().is_finished() {
        tokio::time::sleep(short).await;
    }
    assert_eq!(space.read(long, move || answer(3)).await, answer(3));
    assert_eq!(space.read(long, move || answer(4)).await, answer(4));
}

#[test]
fn the_space_of_every_root_that_answers_is_reported() {
    let folder = TempDir::new().unwrap();
    let roots = HashMap::from([
        (3, folder.path().to_owned()),
        (4, folder.path().join("missing")),
    ]);
    let space = free_space(roots);
    assert_eq!(space.len(), 1);
    assert_eq!(space[0].storage_root_id, StorageRootId(3));
    assert!(space[0].total_bytes > 0 && space[0].free_bytes <= space[0].total_bytes);
}
