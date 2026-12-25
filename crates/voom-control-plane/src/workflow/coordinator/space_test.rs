use super::*;
use crate::cases::media::check_original::tests::run;
use crate::cases::media::original_swaps::tests::Library;
use voom_store::test_support::TEST_STORAGE_ROOT_ID;

#[test]
fn space_is_shown_in_gigabytes() {
    for (bytes, shown) in [(0, "0.0"), (999_999_999, "0.9"), (12_340_000_000, "12.3")] {
        assert_eq!(gigabytes(bytes), shown);
    }
}

#[tokio::test]
async fn an_output_folder_belongs_to_the_innermost_root() {
    let library = Library::new().await;
    let roots = library.cp.list_library_roots(None).await.unwrap();
    let [root] = roots.as_slice() else {
        unreachable!("{roots:?}");
    };
    let inner = LibraryRoot {
        id: StorageRootId(5),
        provider_locator: voom_core::ProviderLocator::new("/films/new".to_owned()).unwrap(),
        ..root.clone()
    };
    let roots = [root.clone(), inner];
    for (path, expected) in [
        ("/films/new/out", StorageRootId(5)),
        ("/films/newer", TEST_STORAGE_ROOT_ID),
    ] {
        assert_eq!(root_of_path(&roots, Path::new(path)), Some(expected));
    }
    assert_eq!(root_of_path(&roots[1..], Path::new("/films")), None);
}

#[tokio::test]
async fn an_output_folder_is_found_through_a_link_and_a_relative_path() {
    let library = Library::new().await;
    let folder = tempfile::tempdir().unwrap();
    let real = folder.path().canonicalize().unwrap().join("films");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, folder.path().join("link")).unwrap();
    let mut roots = library.cp.list_library_roots(None).await.unwrap();
    let up = std::env::current_dir().unwrap().components().count() - 1;
    let relative = Path::new(&"../".repeat(up)).join(real.strip_prefix("/").unwrap());
    for (root, path) in [
        (&real, folder.path().join("link/new/out")),
        (&real, relative.join("new")),
        // The root itself is known by the name of the link.
        (&folder.path().join("link"), folder.path().join("link/out")),
    ] {
        let locator = root.to_str().unwrap().to_owned();
        roots[0].provider_locator = voom_core::ProviderLocator::new(locator).unwrap();
        let found = root_of_folder(&roots, &path).await;
        assert_eq!(found, Some(TEST_STORAGE_ROOT_ID), "{}", path.display());
    }
    assert_eq!(root_of_folder(&roots, folder.path()).await, None);
}

#[tokio::test]
async fn a_file_waits_for_active_ones_when_storage_is_low() {
    let library = Library::new().await;
    let roots = [TEST_STORAGE_ROOT_ID];
    let has_space = |is_any_active| {
        let job = JobId(90);
        library
            .cp
            .has_space_for_more_files(job, &roots, is_any_active, 3)
    };
    assert!(has_space(true).await.unwrap());
    library.has_free(49).await;
    assert!(!has_space(true).await.unwrap());
    assert_eq!(
        has_space(false).await.unwrap_err().code(),
        "POLICY_EXECUTION_ERROR"
    );

    // While space is being freed the run waits, but not longer than its job is open.
    library.replaced().await;
    let error = has_space(false).await.unwrap_err();
    assert!(error.to_string().contains("succeeded"), "{error}");
    run(&library.cp, "DELETE FROM storage_space").await;
    assert!(has_space(false).await.unwrap());
}
