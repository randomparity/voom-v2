use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use tempfile::TempDir;

use super::*;

fn write_file(root: &Path, relative: &str, contents: &[u8]) {
    let target = root.join(relative);
    if let Some(parent) = target.parent() {
        assert!(fs::create_dir_all(parent).is_ok(), "create {parent:?}");
    }
    assert!(fs::write(target, contents).is_ok(), "write {relative:?}");
}

fn scan(dir: &Path, allowlist: &[String]) -> Option<WalkOutcome> {
    let walked = scan_root(dir, allowlist, &AtomicU64::new(0));
    assert!(
        walked.is_ok(),
        "walk failed: {:?}",
        walked.as_ref().err().map(ToString::to_string)
    );
    walked.ok()
}

fn primary_locators(outcome: &WalkOutcome) -> Vec<&str> {
    outcome
        .candidates
        .iter()
        .map(|candidate| candidate.primary.locator.as_str())
        .collect()
}

#[test]
fn discovery_order_is_deterministic_across_runs() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    // Deliberately scrambled creation order; read_dir order is unspecified,
    // so the walker must sort per directory itself.
    write_file(dir.path(), "c.mkv", b"x");
    write_file(dir.path(), "a.mkv", b"x");
    write_file(dir.path(), "b.mkv", b"x");
    write_file(dir.path(), "nested/z.mkv", b"x");
    write_file(dir.path(), "nested/y.mkv", b"x");

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(
        primary_locators(&outcome),
        vec!["a.mkv", "b.mkv", "c.mkv", "nested/y.mkv", "nested/z.mkv"]
    );
    assert_eq!(outcome.skipped_count, 0);
}

#[test]
fn holding_folders_are_left_out_and_other_hidden_folders_are_not() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    for file in [
        ".voom-held/film.mkv",
        ".voom-held/shows/film.srt",
        ".hidden/a.mkv",
        "film.mkv",
        "inner-root/.voom-held/b.mkv",
        "other/.Voom-Held/c.mkv",
        "other/.voom-held.mkv",
    ] {
        write_file(dir.path(), file, b"x");
    }

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(
        primary_locators(&outcome),
        [".hidden/a.mkv", "film.mkv", "other/.voom-held.mkv"]
    );
    assert_eq!(outcome.skipped_count, 0);
    assert!(
        outcome
            .candidates
            .iter()
            .all(|file| file.sidecars.is_empty())
    );
}

#[test]
fn symlinks_inside_root_are_skipped_and_counted_without_being_followed() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    write_file(dir.path(), "real.mkv", b"x");
    write_file(dir.path(), "subdir/inner.mkv", b"x");
    assert!(
        symlink(dir.path().join("real.mkv"), dir.path().join("alias.mkv")).is_ok(),
        "seed file symlink"
    );
    assert!(
        symlink(dir.path().join("subdir"), dir.path().join("dir-link")).is_ok(),
        "seed dir symlink"
    );

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(
        primary_locators(&outcome),
        vec!["real.mkv", "subdir/inner.mkv"]
    );
    assert_eq!(outcome.skipped_count, 2);
}

#[test]
fn leaf_symlink_pointing_outside_root_is_skipped_without_following() {
    let Ok(outside) = TempDir::new() else {
        return;
    };
    let Ok(dir) = TempDir::new() else {
        return;
    };
    let outside_target = outside.path().join("secret.txt");
    assert!(fs::write(&outside_target, b"must-not-be-scanned").is_ok());
    write_file(dir.path(), "movie.mkv", b"x");
    assert!(
        symlink(outside_target, dir.path().join("link.mkv")).is_ok(),
        "seed escaping symlink"
    );

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(primary_locators(&outcome), vec!["movie.mkv"]);
    assert_eq!(outcome.skipped_count, 1);
}

#[test]
fn traversal_and_unsafe_components_never_become_locators() {
    assert!(build_relative_locator("../escape").is_err());
    assert!(build_relative_locator("a/../b.mkv").is_err());
    assert!(build_relative_locator("a/./b.mkv").is_err());
    assert!(build_relative_locator("a//b.mkv").is_err());
    assert!(build_relative_locator("").is_err());
    assert!(build_relative_locator("a/b\0c.mkv").is_err());
    // Leading-dash and ordinary names stay untouched.
    assert!(build_relative_locator("-foo.mkv").is_ok());
    assert!(build_relative_locator("dir/sub/file.mkv").is_ok());
    assert!(component_is_safe("plain"));
    assert!(!component_is_safe("."));
    assert!(!component_is_safe(".."));
    assert!(!component_is_safe(""));
    assert!(!component_is_safe("n\0ul"));
}

#[test]
fn escape_guard_rejects_paths_outside_the_canonical_root() {
    let root = Path::new("/srv/media");
    assert!(joined_escapes_root(root, Path::new("/srv/other/x.mkv")));
    assert!(joined_escapes_root(
        root,
        Path::new("/srv/media-sibling/x.mkv")
    ));
    assert!(!joined_escapes_root(root, Path::new("/srv/media/a/x.mkv")));
    assert!(!joined_escapes_root(root, Path::new("/srv/media/x.mkv")));
}

#[test]
fn allowlist_restricts_primaries_while_sidecars_stay_attached() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    write_file(dir.path(), "song.mp3", b"x");
    write_file(dir.path(), "song.srt", b"x");
    write_file(dir.path(), "movie.mkv", b"x");

    let Some(outcome) = scan(dir.path(), &["mp3".to_owned()]) else {
        return;
    };

    assert_eq!(primary_locators(&outcome), vec!["song.mp3"]);
    assert_eq!(outcome.candidates.len(), 1);
    assert_eq!(
        outcome.candidates[0]
            .sidecars
            .iter()
            .map(|sidecar| sidecar.locator.as_str())
            .collect::<Vec<_>>(),
        vec!["song.srt"]
    );
    assert_eq!(outcome.candidates[0].primary.kind, None);
    // movie.mkv fell outside the allowlist and is counted, not emitted.
    assert_eq!(outcome.skipped_count, 1);
}

#[test]
fn empty_root_completes_with_discovered_zero() {
    let Ok(dir) = TempDir::new() else {
        return;
    };

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert!(outcome.candidates.is_empty());
    assert_eq!(outcome.skipped_count, 0);
}

#[test]
fn non_utf8_filename_is_skipped_and_counted() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    write_file(dir.path(), "good.mkv", b"x");
    let bad_name = std::ffi::OsStr::from_bytes(b"\xff\xfebad.mkv");
    // APFS rejects non-UTF-8 filenames outright, so macOS runners cannot seed
    // the fixture; the skip-counting contract still holds on ext4-style
    // filesystems, and elsewhere the test degrades to the single good file.
    if fs::write(dir.path().join(bad_name), b"x").is_err() {
        let Some(outcome) = scan(dir.path(), &[]) else {
            return;
        };
        assert_eq!(primary_locators(&outcome), vec!["good.mkv"]);
        return;
    }

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(primary_locators(&outcome), vec!["good.mkv"]);
    assert_eq!(outcome.skipped_count, 1);
}

#[test]
fn leading_dash_filename_passes_through_untouched() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    write_file(dir.path(), "-foo.mkv", b"x");

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(primary_locators(&outcome), vec!["-foo.mkv"]);
    assert_eq!(outcome.candidates[0].primary.kind, None);
    assert!(
        outcome.candidates[0]
            .primary
            .locator
            .as_str()
            .starts_with('-')
    );
}

#[test]
fn longest_stem_matching_groups_sidecars_from_the_walk() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    write_file(dir.path(), "movie/movie.mkv", b"x");
    write_file(dir.path(), "movie/movie.srt", b"x");
    write_file(dir.path(), "movie2/movie2.mkv", b"x");
    write_file(dir.path(), "movie2/movie2.srt", b"x");
    write_file(dir.path(), "orphan/note.srt", b"x");

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(
        primary_locators(&outcome),
        vec!["movie/movie.mkv", "movie2/movie2.mkv"]
    );
    assert_eq!(
        outcome.candidates[0]
            .sidecars
            .iter()
            .map(|sidecar| sidecar.locator.as_str())
            .collect::<Vec<_>>(),
        vec!["movie/movie.srt"]
    );
    // movie2.srt must anchor to movie2.mkv, never to the shorter-stem
    // movie.mkv — the control-plane ancestor-replacement regression.
    assert_eq!(
        outcome.candidates[1]
            .sidecars
            .iter()
            .map(|sidecar| sidecar.locator.as_str())
            .collect::<Vec<_>>(),
        vec!["movie2/movie2.srt"]
    );
    // The orphan subtitle has no primary and degrades to a counted skip.
    assert_eq!(outcome.skipped_count, 1);
    assert_eq!(
        outcome.candidates[0].sidecars[0].kind,
        Some("external_subtitle")
    );
}

#[test]
fn trailer_suffix_files_are_sidecars_with_trailer_role() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    write_file(dir.path(), "film.mkv", b"x");
    write_file(dir.path(), "film-trailer.mkv", b"x");
    write_file(dir.path(), "other.mp4", b"x");
    write_file(dir.path(), "other.trailer.mp4", b"x");

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    assert_eq!(primary_locators(&outcome), vec!["film.mkv", "other.mp4"]);
    let sidecar_roles = |index: usize| -> Vec<(&str, Option<&str>)> {
        outcome.candidates[index]
            .sidecars
            .iter()
            .map(|sidecar| (sidecar.locator.as_str(), sidecar.kind))
            .collect()
    };
    // Both trailers carry a media extension, so they must route to sidecars
    // with the trailer role — never to primaries.
    assert_eq!(
        sidecar_roles(0),
        vec![("film-trailer.mkv", Some("trailer"))]
    );
    assert_eq!(
        sidecar_roles(1),
        vec![("other.trailer.mp4", Some("trailer"))]
    );
    assert_eq!(outcome.skipped_count, 0);
}

#[test]
fn identity_records_dev_and_ino_from_stat_metadata() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    write_file(dir.path(), "movie.mkv", b"x");

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    let metadata = fs::metadata(dir.path().join("movie.mkv"));
    assert!(metadata.is_ok(), "stat seeded file");
    let Some(metadata) = metadata.ok() else {
        return;
    };
    let expected = format!("dev={};ino={}", metadata.dev(), metadata.ino());
    assert_eq!(
        outcome.candidates[0].primary.provider_object_identity,
        expected
    );
    assert!(metadata.len() >= 1);
    assert_eq!(outcome.candidates[0].primary.size_bytes, metadata.len());
    // RFC 3339 shape: date, separator, time.
    let modified_at = &outcome.candidates[0].primary.modified_at;
    assert!(
        modified_at.len() >= 20,
        "timestamp too short: {modified_at}"
    );
    assert!(modified_at.contains('T'), "not RFC 3339: {modified_at}");
}

#[test]
fn missing_symlinked_and_non_directory_roots_are_root_level_failures() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    let missing = dir.path().join("does-not-exist");
    assert!(matches!(
        scan_root(&missing, &[], &AtomicU64::new(0)),
        Err(RootUnavailable { .. })
    ));

    write_file(dir.path(), "plain.txt", b"x");
    assert!(matches!(
        scan_root(&dir.path().join("plain.txt"), &[], &AtomicU64::new(0)),
        Err(RootUnavailable { .. })
    ));

    let Ok(other) = TempDir::new() else {
        return;
    };
    assert!(
        symlink(other.path(), dir.path().join("root-link")).is_ok(),
        "seed symlinked root"
    );
    assert!(matches!(
        scan_root(&dir.path().join("root-link"), &[], &AtomicU64::new(0)),
        Err(RootUnavailable { .. })
    ));
}

#[test]
fn depth_overflow_degrades_to_a_counted_skip() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    let mut deep = dir.path().to_path_buf();
    for level in 0..=MAX_WALK_DEPTH {
        deep.push(format!("level-{level}"));
        assert!(fs::create_dir_all(&deep).is_ok(), "mkdir level {level}");
    }
    write_file(&deep, "bottom.mkv", b"x");

    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };

    // The deepest directories exceed MAX_WALK_DEPTH and are counted as skips
    // instead of recursing without bound.
    assert!(outcome.candidates.is_empty());
    assert!(outcome.skipped_count >= 1);
    // A skipped subtree cannot justify marking unseen inventory entries missing.
    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    let incomplete = walk_root(
        dir.path(),
        &[],
        &ScanPatterns::default(),
        &AtomicU64::new(0),
        &voom_core::ScanScope::Inventory,
        Some(sender),
    );
    assert!(incomplete.is_err());
}

#[test]
fn ass_sidecars_keep_longest_stem_grouping_and_orphan_skips() {
    let directory = TempDir::new();
    assert!(directory.is_ok(), "create test root");
    let Some(dir) = directory.ok() else {
        return;
    };
    for name in [
        "movie.mkv",
        "movie.extended.mkv",
        "movie.extended.fra.AsS",
        "movie.eng.srt",
        "orphan.ass",
        "movie.vtt",
    ] {
        assert!(fs::write(dir.path().join(name), b"fixture").is_ok());
    }
    let Some(outcome) = scan(dir.path(), &[]) else {
        return;
    };
    let grouped: Vec<_> = outcome
        .candidates
        .iter()
        .map(|candidate| {
            (
                candidate.primary.locator.as_str(),
                candidate
                    .sidecars
                    .iter()
                    .map(|sidecar| (sidecar.locator.as_str(), sidecar.kind))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        grouped,
        vec![
            (
                "movie.extended.mkv",
                vec![("movie.extended.fra.AsS", Some("external_subtitle"))]
            ),
            (
                "movie.mkv",
                vec![("movie.eng.srt", Some("external_subtitle"))]
            ),
        ]
    );
    assert_eq!(
        outcome.skipped_count, 2,
        "orphan ASS and unsupported VTT stay visible as skips"
    );
}

#[test]
fn the_progress_goes_up_with_every_entry() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    for name in ["a.mkv", "a.srt", "sub/c.mkv"] {
        fs::write(dir.path().join(name), b"x").unwrap();
    }
    let progress = AtomicU64::new(0);

    scan_root(dir.path(), &[], &progress).unwrap();

    // Once when an entry is listed, once when it is done, and once when the sidecar is matched.
    assert_eq!(progress.into_inner(), 9);
}

/// Takes every right away from `path`. False when this user can read it all the same, as root can.
fn lock(path: &Path) -> bool {
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    fs::read_dir(path).is_err()
}

fn unlock(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_folder_that_cannot_be_read_is_named_and_the_others_are_scanned() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "a.mkv", b"x");
    write_file(dir.path(), "shows/locked/b.mkv", b"x");
    write_file(dir.path(), "shows/open/c.mkv", b"x");
    let locked = dir.path().join("shows/locked");
    let is_locked = lock(&locked);

    let outcome = scan(dir.path(), &[]);
    unlock(&locked);

    if is_locked {
        let outcome = outcome.unwrap();
        assert_eq!(primary_locators(&outcome), ["a.mkv", "shows/open/c.mkv"]);
        assert_eq!(outcome.skipped_count, 1);
        let unread: Vec<_> = outcome
            .unread
            .iter()
            .map(ProviderRelativeLocator::as_str)
            .collect();
        assert_eq!(unread, ["shows/locked"]);
    }
}

#[test]
fn a_file_that_cannot_be_looked_at_is_named() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "shows/a.mkv", b"x");
    let shows = dir.path().join("shows");
    // The names in the folder can be read, and nothing else about them.
    fs::set_permissions(&shows, fs::Permissions::from_mode(0o400)).unwrap();
    let is_locked = fs::metadata(shows.join("a.mkv")).is_err();

    let outcome = scan(dir.path(), &[]);
    unlock(&shows);

    if is_locked {
        let outcome = outcome.unwrap();
        assert!(outcome.candidates.is_empty());
        let unread: Vec<_> = outcome
            .unread
            .iter()
            .map(ProviderRelativeLocator::as_str)
            .collect();
        assert_eq!(unread, ["shows/a.mkv"]);
    }
}

fn walker(root: &Path) -> Walker<'_> {
    static PROGRESS: AtomicU64 = AtomicU64::new(0);
    static NO_PATTERNS: ScanPatterns = ScanPatterns {
        include: Vec::new(),
        exclude: Vec::new(),
    };
    Walker {
        inventory: None,
        coverage_errors: 0,
        canonical_root: root.canonicalize().unwrap(),
        extension_allowlist: &[],
        patterns: &NO_PATTERNS,
        progress: &PROGRESS,
        outcome: WalkOutcome::default(),
        primary_locators: Vec::new(),
        left_out_primaries: Vec::new(),
        pending_sidecars: Vec::new(),
    }
}

#[test]
fn a_folder_that_is_read_in_part_is_an_error_and_its_files_count() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "a.mkv", b"x");
    write_file(dir.path(), "b.mkv", b"x");
    let mut walker = walker(dir.path());
    let mut entries: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
    entries.insert(1, Err(io::Error::from(io::ErrorKind::HostUnreachable)));

    let result = walker.walk_entries(entries.into_iter(), Path::new(""), 0);

    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::HostUnreachable);
    assert_eq!(primary_locators(&walker.outcome), ["a.mkv", "b.mkv"]);
}

#[test]
fn a_file_whose_date_cannot_be_used_is_named() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "old.mkv", b"x");
    let file = fs::File::open(dir.path().join("old.mkv")).unwrap();
    file.set_modified(UNIX_EPOCH - std::time::Duration::from_secs(9))
        .unwrap();
    let outcome = scan(dir.path(), &[]).unwrap();
    assert!(outcome.candidates.is_empty());
    let unread = outcome.unread.iter().map(ProviderRelativeLocator::as_str);
    assert_eq!(unread.collect::<Vec<_>>(), ["old.mkv"]);
}

#[test]
fn many_unread_files_of_one_folder_are_named_by_the_folder() {
    let dir = TempDir::new().unwrap();
    let shows = dir.path().join("shows/one");
    for number in 0..=MAX_UNREAD_PER_FOLDER {
        write_file(&shows, &format!("{number}.mkv"), b"x");
    }
    write_file(dir.path(), "shows/two.mkv", b"x");
    fs::set_permissions(&shows, fs::Permissions::from_mode(0o400)).unwrap();
    let is_locked = fs::metadata(shows.join("0.mkv")).is_err();

    let outcome = scan(dir.path(), &[]);
    unlock(&shows);

    if is_locked {
        let outcome = outcome.unwrap();
        assert_eq!(primary_locators(&outcome), ["shows/two.mkv"]);
        let unread = outcome.unread.iter().map(ProviderRelativeLocator::as_str);
        assert_eq!(unread.collect::<Vec<_>>(), ["shows/one"]);
    }
}

#[test]
fn unread_folders_in_many_places_do_not_hide_what_lies_around_them() {
    let dir = TempDir::new().unwrap();
    let extras: Vec<_> = (0..=MAX_UNREAD_PER_FOLDER)
        .map(|number| dir.path().join(format!("movies/{number:0>2}/extras")))
        .collect();
    for extra in &extras {
        fs::create_dir_all(extra).unwrap();
        fs::set_permissions(extra, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let is_locked = fs::read_dir(&extras[0]).is_err();

    let outcome = scan(dir.path(), &[]);
    for extra in &extras {
        unlock(extra);
    }

    if is_locked {
        let unread = outcome.unwrap().unread;
        assert_eq!(unread.len(), extras.len());
        assert_eq!(unread[0].as_str(), "movies/00/extras");
    }
}

#[test]
fn a_path_that_does_not_exist_any_more_is_not_named() {
    let dir = TempDir::new().unwrap();
    let mut walker = walker(dir.path());
    for (path, kind) in [
        ("gone.mkv", io::ErrorKind::NotFound),
        ("denied.mkv", io::ErrorKind::PermissionDenied),
        ("lost.mkv", io::ErrorKind::HostUnreachable),
    ] {
        walker.skip_unread(Path::new(path), &io::Error::from(kind));
    }
    assert_eq!(walker.outcome.skipped_count, 3);
    let unread = walker
        .outcome
        .unread
        .iter()
        .map(ProviderRelativeLocator::as_str);
    assert_eq!(unread.collect::<Vec<_>>(), ["denied.mkv", "lost.mkv"]);
}

#[test]
fn a_root_that_cannot_be_read_fails_the_scan() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "a.mkv", b"x");
    let is_locked = lock(dir.path());
    let result = scan_root(dir.path(), &[], &AtomicU64::new(0));
    unlock(dir.path());
    if is_locked {
        let message = result.unwrap_err().to_string();
        assert!(message.contains("cannot read "), "{message}");
    }
}

#[test]
fn more_unread_folders_than_a_result_can_name_fail_the_scan() {
    let dir = TempDir::new().unwrap();
    let folders: Vec<_> = (0..200)
        .map(|number| dir.path().join(format!("{number:0>200}")))
        .collect();
    let mut is_locked = true;
    for folder in &folders {
        fs::create_dir(folder).unwrap();
        is_locked = lock(folder);
    }
    let result = scan_root(dir.path(), &[], &AtomicU64::new(0));
    for folder in &folders {
        unlock(folder);
    }
    if is_locked {
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("cannot read 200 files and folders below")
                && message.contains(&format!("such as [\"{:0>200}\"", 0)),
            "{message}"
        );
    }
}

#[test]
fn a_library_of_sound_files_keeps_ogg_files_as_main_files() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["film.mkv", "film.audio-1.opus.ogg"] {
        std::fs::write(dir.path().join(name), b"x").unwrap();
    }
    for (allowlist, main_files, sidecars) in [
        (vec![], 1, 1),
        (vec!["mkv".to_owned(), "ogg".to_owned()], 2, 0),
    ] {
        let found = scan(dir.path(), &allowlist).unwrap().candidates;
        assert_eq!(found.len(), main_files);
        let count: usize = found.iter().map(|film| film.sidecars.len()).sum();
        assert_eq!(count, sidecars);
    }
}

fn scan_with(
    dir: &Path,
    include: &[&str],
    exclude: &[&str],
    scope: &voom_core::ScanScope,
) -> Result<WalkOutcome, RootUnavailable> {
    let owned = |patterns: &[&str]| patterns.iter().map(ToString::to_string).collect();
    let patterns = ScanPatterns {
        include: owned(include),
        exclude: owned(exclude),
    };
    walk_root(dir, &[], &patterns, &AtomicU64::new(0), scope, None)
}

#[test]
fn an_excluded_folder_is_not_opened() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "a.mkv", b"x");
    write_file(dir.path(), "@Recently-Snapshot/a.mkv", b"x");
    let locked = dir.path().join("@Recently-Snapshot");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let exclude = ["@Recently-Snapshot"];
    let left_out = scan_with(dir.path(), &[], &exclude, &voom_core::ScanScope::Full);
    let read = scan_with(dir.path(), &[], &[], &voom_core::ScanScope::Full);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    let left_out = left_out.unwrap();
    assert_eq!(primary_locators(&left_out), ["a.mkv"]);
    assert_eq!(left_out.unread, []);
    assert_eq!(left_out.skipped_count, 1);
    // Shows that opening it would have been noticed.
    if !runs_as_root() {
        assert_eq!(read.unwrap().unread.len(), 1);
    }
}

fn runs_as_root() -> bool {
    fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
}

#[test]
fn an_include_pattern_selects_main_files_with_their_sidecars() {
    let dir = TempDir::new().unwrap();
    for file in [
        "movies/a.mkv",
        "movies/a.srt",
        "movies/b.mp4",
        "movies/b.srt",
        "other/c.mkv",
    ] {
        write_file(dir.path(), file, b"x");
    }

    let outcome = scan_with(
        dir.path(),
        &["movies/*.mkv"],
        &[],
        &voom_core::ScanScope::Full,
    )
    .unwrap();

    assert_eq!(primary_locators(&outcome), ["movies/a.mkv"]);
    let sidecars = &outcome.candidates[0].sidecars;
    assert_eq!(sidecars.len(), 1);
    assert_eq!(sidecars[0].locator.as_str(), "movies/a.srt");
}

#[test]
fn a_sidecar_of_a_file_that_is_left_out_does_not_go_to_another_file() {
    let dir = TempDir::new().unwrap();
    for file in ["film.mkv", "film.srt", "film-long.mkv", "film-long.srt"] {
        write_file(dir.path(), file, b"x");
    }

    for exclude in ["film-long.mkv", "film-long.*"] {
        let outcome = scan_with(dir.path(), &[], &[exclude], &voom_core::ScanScope::Full).unwrap();
        assert_eq!(primary_locators(&outcome), ["film.mkv"], "{exclude}");
        let sidecars = &outcome.candidates[0].sidecars;
        assert_eq!(sidecars.len(), 1, "{exclude}");
        assert_eq!(sidecars[0].locator.as_str(), "film.srt", "{exclude}");
    }
}

#[test]
fn an_inventory_leaves_out_the_same_files() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "a.mkv", b"x");
    write_file(dir.path(), "trash/b.mkv", b"x");
    write_file(dir.path(), "c.sample.mkv", b"x");
    let patterns = ScanPatterns {
        include: Vec::new(),
        exclude: vec!["trash".to_owned(), "*.sample.mkv".to_owned()],
    };
    let (sender, mut files) = tokio::sync::mpsc::channel(8);

    walk_root(
        dir.path(),
        &[],
        &patterns,
        &AtomicU64::new(0),
        &voom_core::ScanScope::Inventory,
        Some(sender),
    )
    .unwrap();

    let mut found = Vec::new();
    while let Some(file) = files.blocking_recv() {
        found.push(file.locator.as_str().to_owned());
    }
    assert_eq!(found, ["a.mkv"]);
}

#[test]
fn a_file_that_is_left_out_cannot_be_verified() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "trash/b.mkv", b"x");
    let target = ProviderRelativeLocator::new("trash/b.mkv".to_owned()).unwrap();
    let scope = voom_core::ScanScope::Verify(target);

    let error = scan_with(dir.path(), &[], &["trash"], &scope).unwrap_err();

    assert!(error.message.contains("leave this file out"), "{error}");
    assert!(
        scan_with(dir.path(), &[], &["other"], &scope).is_err(),
        "verification cannot fall back to a root walk"
    );
}

#[test]
fn inventory_respects_left_out_contenders_and_keeps_the_full_matchers_roles() {
    let dir = TempDir::new().unwrap();
    for path in [
        "A/movie.mkv",
        "A/movie.ogg",
        "A/movie-trailer.mkv",
        "A/movie.jpg",
        "A/movie.nfo",
        "A/movie.en.srt",
        "B/movie.en.mkv",
        "C/movie.mkv",
        "C/movie.srt",
        ".voom-held/movie.ass",
    ] {
        write_file(dir.path(), path, b"x");
    }
    let patterns = ScanPatterns {
        include: vec![],
        exclude: vec!["C/movie.mkv".to_owned()],
    };
    let (sender, mut files) = tokio::sync::mpsc::channel(8);
    let outcome = walk_root(
        dir.path(),
        &[],
        &patterns,
        &AtomicU64::new(0),
        &voom_core::ScanScope::Inventory,
        Some(sender),
    )
    .unwrap();
    assert_eq!(
        files.blocking_recv().unwrap().locator.as_str(),
        "A/movie.mkv"
    );
    assert_eq!(
        files.blocking_recv().unwrap().locator.as_str(),
        "B/movie.en.mkv"
    );
    assert!(files.blocking_recv().is_none());
    assert_eq!(
        primary_locators(&outcome),
        ["A/movie.mkv", "B/movie.en.mkv"]
    );
    assert!(outcome.candidates[1].sidecars.is_empty());
    let roles = outcome.candidates[0]
        .sidecars
        .iter()
        .map(|s| s.kind.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        roles,
        [
            "trailer",
            "external_subtitle",
            "poster",
            "nfo",
            "external_audio"
        ]
    );
}
