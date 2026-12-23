use super::*;
use crate::payload::{Event, EventKind};
use serde::Serialize;
use serde::de::DeserializeOwned;
use time::OffsetDateTime;

/// Assert that `valid` round-trips and that injecting a top-level unknown field
/// is rejected by `#[serde(deny_unknown_fields)]`.
fn assert_rejects_unknown<T: Serialize + DeserializeOwned>(valid: &T) {
    let base = serde_json::to_value(valid).unwrap();
    assert!(
        serde_json::from_value::<T>(base.clone()).is_ok(),
        "base instance should deserialize: {base}"
    );
    let mut tampered = base;
    tampered
        .as_object_mut()
        .expect("payload struct serializes to a JSON object")
        .insert("__unknown".to_owned(), serde_json::json!(true));
    assert!(
        serde_json::from_value::<T>(tampered).is_err(),
        "unknown top-level field must be rejected"
    );
}

#[test]
fn artifact_ids_preserve_numeric_wire_representation() {
    let payload = ArtifactVerificationStartedPayload {
        artifact_handle_id: voom_core::ArtifactHandleId(61),
        artifact_location_id: voom_core::ArtifactLocationId(62),
        worker_id: voom_core::WorkerId(63),
        path: "/staging/1".to_owned(),
    };

    let json = serde_json::to_value(&payload).unwrap();
    assert_eq!(json["artifact_handle_id"], 61);
    assert_eq!(json["artifact_location_id"], 62);
    assert_eq!(json["worker_id"], 63);
    assert_eq!(
        serde_json::from_value::<ArtifactVerificationStartedPayload>(json).unwrap(),
        payload
    );
}
#[test]
fn artifact_verification_started_payload_round_trip() {
    let p = ArtifactVerificationStartedPayload {
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        artifact_location_id: voom_core::ArtifactLocationId(11),
        worker_id: voom_core::WorkerId(12),
        path: "/var/lib/voom/staging/10".to_owned(),
    };
    let json = serde_json::to_value(Event::ArtifactVerificationStarted(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.verification_started");
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactVerificationStarted(q) if q == p));
    assert_eq!(
        Event::ArtifactVerificationStarted(p).kind(),
        EventKind::ArtifactVerificationStarted
    );
}

#[test]
fn artifact_verification_succeeded_payload_round_trip() {
    let p = ArtifactVerificationSucceededPayload {
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        artifact_location_id: voom_core::ArtifactLocationId(11),
        worker_id: voom_core::WorkerId(12),
        observed_size_bytes: 4096,
        observed_checksum: "blake3:abc123".to_owned(),
    };
    let json = serde_json::to_value(Event::ArtifactVerificationSucceeded(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.verification_succeeded");
    assert_eq!(json["payload"]["observed_size_bytes"], 4096);
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactVerificationSucceeded(q) if q == p));
    assert_eq!(
        Event::ArtifactVerificationSucceeded(p).kind(),
        EventKind::ArtifactVerificationSucceeded
    );
}

#[test]
fn artifact_verification_failed_payload_round_trip() {
    let p = ArtifactVerificationFailedPayload {
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        artifact_location_id: voom_core::ArtifactLocationId(11),
        worker_id: voom_core::WorkerId(12),
        error_code: "ARTIFACT_CHECKSUM_MISMATCH".to_owned(),
    };
    let json = serde_json::to_value(Event::ArtifactVerificationFailed(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.verification_failed");
    assert_eq!(json["payload"]["error_code"], "ARTIFACT_CHECKSUM_MISMATCH");
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactVerificationFailed(q) if q == p));
    assert_eq!(
        Event::ArtifactVerificationFailed(p).kind(),
        EventKind::ArtifactVerificationFailed
    );
}

#[test]
fn artifact_verification_succeeded_rejects_failure_shape() {
    let raw = serde_json::json!({
        "kind": "artifact.verification_succeeded",
        "payload": {
            "verification_id": 20,
            "artifact_handle_id": 10,
            "artifact_location_id": 11,
            "worker_id": 12,
            "error_code": "ARTIFACT_CHECKSUM_MISMATCH"
        }
    });
    let err = serde_json::from_value::<Event>(raw).unwrap_err();
    assert!(
        err.to_string().contains("observed_size_bytes"),
        "missing success facts should reject: {err}"
    );
}

#[test]
fn artifact_commit_started_payload_round_trip() {
    let p = ArtifactCommitStartedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        source_file_version_id: voom_core::FileVersionId(12),
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        target_path: "/media/final.bin".to_owned(),
        temp_path: "/media/.final.bin.tmp".to_owned(),
    };
    let json = serde_json::to_value(Event::ArtifactCommitStarted(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.commit_started");
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitStarted(q) if q == p));
    assert_eq!(
        Event::ArtifactCommitStarted(p).kind(),
        EventKind::ArtifactCommitStarted
    );
}

#[test]
fn artifact_commit_completed_payload_round_trip() {
    let p = ArtifactCommitCompletedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        result_file_version_id: voom_core::FileVersionId(31),
        result_file_location_id: voom_core::FileLocationId(32),
        target_path: "/media/final.bin".to_owned(),
        gate_evaluated_lease_ids: vec![voom_core::UseLeaseId(7), voom_core::UseLeaseId(9)],
    };
    let json = serde_json::to_value(Event::ArtifactCommitCompleted(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.commit_completed");
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitCompleted(q) if q == p));
    assert_eq!(
        Event::ArtifactCommitCompleted(p).kind(),
        EventKind::ArtifactCommitCompleted
    );
}

#[test]
fn artifact_commit_completed_payload_defaults_missing_gate_lease_ids() {
    // Records written before #270 lack `gate_evaluated_lease_ids`; the
    // `#[serde(default)]` contract decodes them to an empty vec. Drop the key
    // from a serialized payload and confirm it round-trips to empty.
    let mut value = serde_json::to_value(ArtifactCommitCompletedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        result_file_version_id: voom_core::FileVersionId(31),
        result_file_location_id: voom_core::FileLocationId(32),
        target_path: "/media/final.bin".to_owned(),
        gate_evaluated_lease_ids: vec![voom_core::UseLeaseId(1), voom_core::UseLeaseId(2)],
    })
    .unwrap();
    value
        .as_object_mut()
        .unwrap()
        .remove("gate_evaluated_lease_ids");
    let back: ArtifactCommitCompletedPayload = serde_json::from_value(value).unwrap();
    assert!(back.gate_evaluated_lease_ids.is_empty());
}

#[test]
fn artifact_commit_failed_pre_mutation_payload_round_trip() {
    let p = ArtifactCommitFailedPreMutationPayload {
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        commit_record_id: None,
        target_path: "/media/final.bin".to_owned(),
        error_code: "ARTIFACT_NOT_VERIFIED".to_owned(),
        message: "staged artifact has no successful verification".to_owned(),
    };
    let json = serde_json::to_value(Event::ArtifactCommitFailedPreMutation(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.commit_failed_pre_mutation");
    assert_eq!(json["payload"]["commit_record_id"], serde_json::Value::Null);
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitFailedPreMutation(q) if q == p));
    assert_eq!(
        Event::ArtifactCommitFailedPreMutation(p).kind(),
        EventKind::ArtifactCommitFailedPreMutation
    );
}

#[test]
fn artifact_commit_recovery_required_payload_round_trip() {
    let p = ArtifactCommitRecoveryRequiredPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        target_path: "/media/final.bin".to_owned(),
        temp_path: "/media/.final.bin.tmp".to_owned(),
        recovery_reason: "target_appeared_after_prepare".to_owned(),
        error_code: "TARGET_EXISTS".to_owned(),
        message: "target path appeared during promotion".to_owned(),
    };
    let json = serde_json::to_value(Event::ArtifactCommitRecoveryRequired(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.commit_recovery_required");
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitRecoveryRequired(q) if q == p));
    assert_eq!(
        Event::ArtifactCommitRecoveryRequired(p).kind(),
        EventKind::ArtifactCommitRecoveryRequired
    );
}

#[test]
fn artifact_commit_intent_recorded_payload_round_trip() {
    let p = ArtifactCommitIntentRecordedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        owner_node_id: voom_core::NodeId(3),
        target_root_id: voom_core::StorageRootId(4),
        target_provider_relative_locator: "library/incoming/final.bin".to_owned(),
        started_at: OffsetDateTime::UNIX_EPOCH,
    };
    let json = serde_json::to_value(Event::ArtifactCommitIntentRecorded(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.commit_intent_recorded");
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitIntentRecorded(q) if q == p));
    assert_eq!(
        Event::ArtifactCommitIntentRecorded(p).kind(),
        EventKind::ArtifactCommitIntentRecorded
    );
}

#[test]
fn artifact_commit_intent_authorized_payload_round_trip() {
    let p = ArtifactCommitIntentAuthorizedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        owner_node_id: voom_core::NodeId(3),
        incarnation_id: "inc-7f3a".to_owned(),
        authorized_at: OffsetDateTime::UNIX_EPOCH,
        gate_evaluated_lease_ids: vec![voom_core::UseLeaseId(4), voom_core::UseLeaseId(8)],
    };
    let json = serde_json::to_value(Event::ArtifactCommitIntentAuthorized(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.commit_intent_authorized");
    // The one-time fence value never travels on this event.
    assert!(json["payload"].get("commit_fence").is_none());
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitIntentAuthorized(q) if q == p));
    assert_eq!(
        Event::ArtifactCommitIntentAuthorized(p).kind(),
        EventKind::ArtifactCommitIntentAuthorized
    );
}

#[test]
fn artifact_commit_intent_authorized_payload_defaults_missing_gate_lease_ids() {
    // Records written before the fenced-intent rework lack
    // `gate_evaluated_lease_ids`; the `#[serde(default)]` contract decodes
    // them to an empty vec. Drop the key from a serialized payload and
    // confirm it round-trips to empty.
    let mut value = serde_json::to_value(ArtifactCommitIntentAuthorizedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        owner_node_id: voom_core::NodeId(3),
        incarnation_id: "inc-7f3a".to_owned(),
        authorized_at: OffsetDateTime::UNIX_EPOCH,
        gate_evaluated_lease_ids: vec![voom_core::UseLeaseId(4), voom_core::UseLeaseId(8)],
    })
    .unwrap();
    value
        .as_object_mut()
        .unwrap()
        .remove("gate_evaluated_lease_ids");
    let back: ArtifactCommitIntentAuthorizedPayload = serde_json::from_value(value).unwrap();
    assert!(back.gate_evaluated_lease_ids.is_empty());
}

#[test]
fn artifact_commit_receipt_reported_payload_round_trip() {
    let p = ArtifactCommitReceiptReportedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        kind: "applied".to_owned(),
        reason: None,
        observed_size_bytes: Some(2048),
        observed_checksum: Some("sha256:deadbeef".to_owned()),
        reported_at: OffsetDateTime::UNIX_EPOCH,
    };
    let json = serde_json::to_value(Event::ArtifactCommitReceiptReported(p.clone())).unwrap();
    assert_eq!(json["kind"], "artifact.commit_receipt_reported");
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitReceiptReported(q) if q == p));
    assert_eq!(
        Event::ArtifactCommitReceiptReported(p).kind(),
        EventKind::ArtifactCommitReceiptReported
    );
}

#[test]
fn artifact_commit_receipt_reported_payload_round_trips_absent_observations() {
    // A node that could not observe the promoted artifact reports null
    // observation fields rather than dropping them (`deny_unknown_fields`
    // keeps the shape closed, so `null` distinguishes "not observed" from
    // an unknown field).
    let p = ArtifactCommitReceiptReportedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(31),
        artifact_handle_id: voom_core::ArtifactHandleId(11),
        kind: "outcome_unknown".to_owned(),
        reason: Some("node restarted mid-promotion".to_owned()),
        observed_size_bytes: None,
        observed_checksum: None,
        reported_at: OffsetDateTime::UNIX_EPOCH,
    };
    let json = serde_json::to_value(Event::ArtifactCommitReceiptReported(p.clone())).unwrap();
    assert_eq!(
        json["payload"]["observed_size_bytes"],
        serde_json::Value::Null
    );
    assert_eq!(
        json["payload"]["observed_checksum"],
        serde_json::Value::Null
    );
    let back: Event = serde_json::from_value(json).unwrap();
    assert!(matches!(back, Event::ArtifactCommitReceiptReported(q) if q == p));
}

#[test]
fn artifact_handle_created_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactHandleCreatedPayload {
        artifact_handle_id: voom_core::ArtifactHandleId(1),
        privacy_class: "internal".to_owned(),
        durability_class: "durable".to_owned(),
        mutability: "immutable".to_owned(),
    });
}

#[test]
fn artifact_location_recorded_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactLocationRecordedPayload {
        artifact_location_id: voom_core::ArtifactLocationId(1),
        artifact_handle_id: voom_core::ArtifactHandleId(2),
        kind: "filesystem".to_owned(),
        value: "/media/x".to_owned(),
    });
}

#[test]
fn artifact_location_retired_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactLocationRetiredPayload {
        artifact_location_id: voom_core::ArtifactLocationId(1),
        artifact_handle_id: voom_core::ArtifactHandleId(2),
    });
}

#[test]
fn artifact_lineage_recorded_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactLineageRecordedPayload {
        artifact_lineage_id: 1,
        parent_artifact_id: voom_core::ArtifactHandleId(2),
        child_artifact_id: voom_core::ArtifactHandleId(3),
        operation: "transcode".to_owned(),
    });
}

#[test]
fn artifact_verification_started_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactVerificationStartedPayload {
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        artifact_location_id: voom_core::ArtifactLocationId(11),
        worker_id: voom_core::WorkerId(12),
        path: "/var/lib/voom/staging/10".to_owned(),
    });
}

#[test]
fn artifact_verification_succeeded_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactVerificationSucceededPayload {
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        artifact_location_id: voom_core::ArtifactLocationId(11),
        worker_id: voom_core::WorkerId(12),
        observed_size_bytes: 4096,
        observed_checksum: "blake3:abc123".to_owned(),
    });
}

#[test]
fn artifact_verification_failed_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactVerificationFailedPayload {
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        artifact_location_id: voom_core::ArtifactLocationId(11),
        worker_id: voom_core::WorkerId(12),
        error_code: "ARTIFACT_CHECKSUM_MISMATCH".to_owned(),
    });
}

#[test]
fn artifact_commit_started_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactCommitStartedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        source_file_version_id: voom_core::FileVersionId(12),
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        target_path: "/media/final.bin".to_owned(),
        temp_path: "/media/.final.bin.tmp".to_owned(),
    });
}

#[test]
fn artifact_commit_completed_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactCommitCompletedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        result_file_version_id: voom_core::FileVersionId(31),
        result_file_location_id: voom_core::FileLocationId(32),
        target_path: "/media/final.bin".to_owned(),
        gate_evaluated_lease_ids: Vec::new(),
    });
}

#[test]
fn artifact_commit_failed_pre_mutation_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactCommitFailedPreMutationPayload {
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        commit_record_id: None,
        target_path: "/media/final.bin".to_owned(),
        error_code: "ARTIFACT_NOT_VERIFIED".to_owned(),
        message: "staged artifact has no successful verification".to_owned(),
    });
}

#[test]
fn artifact_commit_recovery_required_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactCommitRecoveryRequiredPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        target_path: "/media/final.bin".to_owned(),
        temp_path: "/media/.final.bin.tmp".to_owned(),
        recovery_reason: "target_appeared_after_prepare".to_owned(),
        error_code: "TARGET_EXISTS".to_owned(),
        message: "target path appeared during promotion".to_owned(),
    });
}

#[test]
fn artifact_commit_intent_recorded_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactCommitIntentRecordedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        verification_id: voom_core::ids::ArtifactVerificationId(20),
        owner_node_id: voom_core::NodeId(3),
        target_root_id: voom_core::StorageRootId(4),
        target_provider_relative_locator: "library/incoming/final.bin".to_owned(),
        started_at: OffsetDateTime::UNIX_EPOCH,
    });
}

#[test]
fn artifact_commit_intent_authorized_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactCommitIntentAuthorizedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        owner_node_id: voom_core::NodeId(3),
        incarnation_id: "inc-7f3a".to_owned(),
        authorized_at: OffsetDateTime::UNIX_EPOCH,
        gate_evaluated_lease_ids: Vec::new(),
    });
}

#[test]
fn artifact_commit_receipt_reported_payload_rejects_unknown_field() {
    assert_rejects_unknown(&ArtifactCommitReceiptReportedPayload {
        commit_record_id: voom_core::ids::ArtifactCommitRecordId(30),
        artifact_handle_id: voom_core::ArtifactHandleId(10),
        kind: "applied".to_owned(),
        reason: None,
        observed_size_bytes: Some(2048),
        observed_checksum: Some("sha256:deadbeef".to_owned()),
        reported_at: OffsetDateTime::UNIX_EPOCH,
    });
}
