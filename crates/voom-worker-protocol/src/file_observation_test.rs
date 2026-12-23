use std::path::Path;

use super::*;

fn unavailable_message(result: Result<ObservedFileFacts, FileObservationError>) -> String {
    let err = result.err();
    assert!(
        matches!(err, Some(FileObservationError::Unavailable(_))),
        "expected Unavailable, got {err:?}"
    );
    match err {
        Some(FileObservationError::Unavailable(message)) => message,
        _ => String::new(),
    }
}

#[tokio::test]
async fn reports_size_hash_and_modified_time_for_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bin");
    tokio::fs::write(&path, b"video bytes").await.unwrap();

    let facts = observe_file_facts(&path).await.unwrap();

    assert_eq!(facts.size_bytes, 11);
    assert_eq!(
        facts.content_hash,
        format!("blake3:{}", blake3::hash(b"video bytes").to_hex())
    );
    assert!(facts.modified_at.is_some());
    assert_eq!(facts.local_file_key, None);
}

#[tokio::test]
async fn missing_path_is_unavailable_with_path_context() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.bin");

    let message = unavailable_message(observe_file_facts(&path).await);

    assert!(message.starts_with("artifact path "), "{message}");
    assert!(message.contains(&path.display().to_string()), "{message}");
}

#[tokio::test]
async fn directory_is_not_a_regular_file() {
    let dir = tempfile::tempdir().unwrap();

    let message = unavailable_message(observe_file_facts(dir.path()).await);

    assert!(
        message.contains(&dir.path().display().to_string()),
        "{message}"
    );
    assert!(message.contains("not a regular file"), "{message}");
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_to_regular_file_is_refused_without_following() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.bin");
    tokio::fs::write(&target, b"target").await.unwrap();
    let link = dir.path().join("link.bin");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let message = unavailable_message(observe_file_facts(&link).await);

    assert!(message.contains("not a regular file"), "{message}");
    assert!(message.contains(&link.display().to_string()), "{message}");
}

#[cfg(unix)]
#[tokio::test]
async fn no_follow_open_refuses_leaf_symlink_swapped_in_after_stat() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.bin");
    tokio::fs::write(&target, b"target").await.unwrap();
    let link = dir.path().join("link.bin");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = open_no_follow(&link).await.err();
    assert!(
        matches!(err, Some(FileObservationError::Unavailable(_))),
        "O_NOFOLLOW open of a symlink must fail as Unavailable, got {err:?}"
    );
    let message = format!("{err:?}");

    assert!(message.contains(&link.display().to_string()), "{message}");
}

fn metadata_of(dir: &Path, name: &str, bytes: &[u8]) -> std::fs::Metadata {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    std::fs::metadata(&path).unwrap()
}

#[test]
fn metadata_changed_detects_length_drift() {
    let dir = tempfile::tempdir().unwrap();
    let before = metadata_of(dir.path(), "before.bin", b"a");
    let after = metadata_of(dir.path(), "after.bin", b"ab");

    assert!(metadata_changed(&before, &after));
    assert!(!metadata_changed(&before, &before));
}

#[test]
fn metadata_changed_detects_mtime_only_drift() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bin");
    std::fs::write(&path, b"unchanged bytes").unwrap();
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    let before = file.metadata().unwrap();

    file.set_modified(before.modified().unwrap() + std::time::Duration::from_mins(1))
        .unwrap();
    let after = file.metadata().unwrap();

    assert_eq!(before.len(), after.len());
    assert_eq!(std::fs::read(&path).unwrap(), b"unchanged bytes");
    assert_ne!(before.modified().unwrap(), after.modified().unwrap());
    assert!(metadata_changed(&before, &after));
}

const MIB: usize = 1024 * 1024;
/// BLAKE3 of `patterned(2 * MIB + 1)`. Content hashes are a persisted contract, so the
/// read buffer size must never change them.
const PINNED_MULTI_CHUNK_HASH: &str =
    "blake3:52dc212cb4cc61cb94d25bd7b1d47b256e4c3a6d68956df50c235c37a2aeacd7";

fn patterned(len: usize) -> Vec<u8> {
    (0..=250_u8).cycle().take(len).collect()
}

#[tokio::test]
async fn hash_matches_one_shot_blake3_at_buffer_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    for len in [MIB, 2 * MIB, 2 * MIB + 1] {
        let bytes = patterned(len);
        let path = dir.path().join(format!("{len}.bin"));
        tokio::fs::write(&path, &bytes).await.unwrap();

        let facts = Box::pin(observe_file_facts(&path)).await.unwrap();

        assert_eq!(usize::try_from(facts.size_bytes).ok(), Some(len));
        assert_eq!(
            facts.content_hash,
            format!("blake3:{}", blake3::hash(&bytes).to_hex()),
            "length {len}"
        );
    }
}

#[tokio::test]
async fn pins_the_multi_chunk_content_hash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi-chunk.bin");
    tokio::fs::write(&path, patterned(2 * MIB + 1))
        .await
        .unwrap();

    let facts = Box::pin(observe_file_facts(&path)).await.unwrap();

    assert_eq!(facts.content_hash, PINNED_MULTI_CHUNK_HASH);
}
