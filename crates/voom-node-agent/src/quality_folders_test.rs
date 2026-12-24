use super::*;

fn file_in(folder: &Path) -> PathBuf {
    std::fs::create_dir_all(folder).unwrap();
    let file = folder.join("encode-1.mkv");
    std::fs::write(&file, b"x").unwrap();
    file
}

#[tokio::test]
async fn a_finished_step_keeps_everything_but_its_working_folders() {
    let step = tempfile::tempdir().unwrap();
    let left = file_in(&step.path().join("voom-quality-abc"));
    let output = file_in(step.path());
    let other = file_in(&step.path().join("other"));

    remove_from_step(step.path()).await;

    assert!(!left.parent().unwrap().exists());
    assert!(output.exists() && other.exists());
}

#[tokio::test]
async fn a_start_removes_working_folders_of_every_step_and_nothing_else() {
    let root = tempfile::tempdir().unwrap();
    let step = root.path().join("workflow-1-file-2-phase-0/node/branch");
    let left = file_in(&step.join("voom-quality-abc"));
    let output = file_in(&step);
    let library = file_in(&root.path().join("Film/a/b/voom-quality-abc"));

    remove_after_crash(&HashMap::from([(1, root.path().to_path_buf())])).await;

    assert!(!left.parent().unwrap().exists());
    assert!(output.exists() && library.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_with_the_name_of_a_working_folder_is_not_followed() {
    let step = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let kept = file_in(elsewhere.path());
    std::os::unix::fs::symlink(elsewhere.path(), step.path().join("voom-quality-abc")).unwrap();

    remove_from_step(step.path()).await;

    assert!(kept.exists());
}
