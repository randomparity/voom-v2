use crate::observe::observe_file_facts;
use std::path::Path;
use voom_worker_protocol::{AudioExpectedFacts, ObservedFileFacts, TranscodeVideoExpectedFacts};

use super::TranscodeVideoError;

pub(super) fn verify_expected_facts(
    stage: &str,
    observed: &ObservedFileFacts,
    expected: &TranscodeVideoExpectedFacts,
) -> Result<(), TranscodeVideoError> {
    if observed.size_bytes == expected.size_bytes && observed.content_hash == expected.content_hash
    {
        Ok(())
    } else {
        Err(TranscodeVideoError::ArtifactChecksumMismatch {
            message: "input facts differ from expected size/hash".to_owned(),
            payload: serde_json::json!({"stage": stage, "expected": expected, "observed": observed}),
        })
    }
}

pub(super) fn verify_observed_match(
    stage: &str,
    before: &ObservedFileFacts,
    after: &ObservedFileFacts,
) -> Result<(), TranscodeVideoError> {
    if before.size_bytes == after.size_bytes && before.content_hash == after.content_hash {
        Ok(())
    } else {
        Err(TranscodeVideoError::ArtifactChecksumMismatch {
            message: "input changed while transcode was running".to_owned(),
            payload: serde_json::json!({"stage": stage, "before": before, "after": after}),
        })
    }
}

pub(super) fn verify_audio_expected_facts(
    stage: &str,
    observed: &ObservedFileFacts,
    expected: &AudioExpectedFacts,
) -> Result<(), TranscodeVideoError> {
    if observed.size_bytes == expected.size_bytes && observed.content_hash == expected.content_hash
    {
        Ok(())
    } else {
        Err(TranscodeVideoError::ArtifactChecksumMismatch {
            message: "input facts differ from expected size/hash".to_owned(),
            payload: serde_json::json!({"stage": stage, "expected": expected, "observed": observed}),
        })
    }
}

pub(super) fn verify_audio_observed_match(
    stage: &str,
    before: &ObservedFileFacts,
    after: &ObservedFileFacts,
) -> Result<(), TranscodeVideoError> {
    if before.size_bytes == after.size_bytes && before.content_hash == after.content_hash {
        Ok(())
    } else {
        Err(TranscodeVideoError::ArtifactChecksumMismatch {
            message: "input changed while audio operation was running".to_owned(),
            payload: serde_json::json!({"stage": stage, "before": before, "after": after}),
        })
    }
}

pub(super) async fn observe_audio_file_facts(
    path: &Path,
) -> Result<ObservedFileFacts, TranscodeVideoError> {
    let observed = observe_file_facts(path)
        .await
        .map_err(TranscodeVideoError::from)?;
    Ok(ObservedFileFacts {
        size_bytes: observed.size_bytes,
        content_hash: observed.content_hash,
        modified_at: observed.modified_at,
        local_file_key: observed.local_file_key,
    })
}
