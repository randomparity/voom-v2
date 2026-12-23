use super::*;

#[tokio::test]
async fn missing_file_is_artifact_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("missing.mkv");

    let err = observe_file_facts(&path).await.unwrap_err();
    let message = err.to_string();

    assert!(matches!(err, ObserveError::ArtifactUnavailable(_)));
    assert!(message.contains(&path.display().to_string()), "{message}");
}

#[tokio::test]
async fn directory_error_includes_path_context() {
    let temp = tempfile::tempdir().unwrap();

    let err = observe_file_facts(temp.path()).await.unwrap_err();
    let message = err.to_string();

    assert!(matches!(err, ObserveError::ArtifactUnavailable(_)));
    assert!(
        message.contains(&temp.path().display().to_string()),
        "{message}"
    );
    assert!(message.contains("not a regular file"), "{message}");
}

#[test]
fn drift_maps_to_checksum_mismatch_with_worker_message() {
    let err = observe_error(FileObservationError::ChangedWhileReading);

    assert_eq!(
        err.to_string(),
        "artifact checksum mismatch: artifact changed while worker was reading it"
    );
}

#[test]
fn unavailable_maps_to_artifact_unavailable_message() {
    let err = observe_error(FileObservationError::Unavailable(
        "artifact path /x: gone".to_owned(),
    ));

    assert_eq!(
        err.to_string(),
        "artifact unavailable: artifact path /x: gone"
    );
}
