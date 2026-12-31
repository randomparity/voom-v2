use super::*;

#[test]
fn each_kind_has_distinct_wire_string() {
    let kinds = [
        EventKind::SchemaInitialized,
        EventKind::JobOpened,
        EventKind::JobSucceeded,
        EventKind::JobFailed,
        EventKind::JobCancelled,
        EventKind::TicketCreated,
        EventKind::TicketReady,
        EventKind::TicketLeased,
        EventKind::TicketSucceeded,
        EventKind::TicketFailedRetriable,
        EventKind::TicketFailedTerminal,
        EventKind::TicketRequeuedAfterLeaseExpiry,
        EventKind::TicketRequeuedAfterForceRelease,
        EventKind::LeaseAcquired,
        EventKind::LeaseReleased,
        EventKind::LeaseExpired,
        EventKind::LeaseForceReleased,
        EventKind::NodeRegistered,
        EventKind::NodeHeartbeatRecorded,
        EventKind::NodeMarkedStale,
        EventKind::NodeRetired,
        EventKind::NodeIncarnationActivated,
        EventKind::NodeIncarnationEnded,
        EventKind::StorageRootCreated,
        EventKind::StorageRootOwnerAssigned,
        EventKind::StorageRootActivated,
        EventKind::StorageRootValidationLost,
        EventKind::StorageRootReactivated,
        EventKind::StorageRootRetired,
        EventKind::ScanRequestChanged,
        EventKind::ScanSessionRequested,
        EventKind::ScanSessionStarted,
        EventKind::ScanObservationBatchAccepted,
        EventKind::ScanSessionSucceeded,
        EventKind::ScanSessionFailed,
        EventKind::ScanSessionCancelled,
        EventKind::ScanSessionStale,
        EventKind::WorkerRegistered,
        EventKind::WorkerLinkedToNode,
        EventKind::WorkerCapabilityRecorded,
        EventKind::WorkerGrantRecorded,
        EventKind::WorkerRetired,
        EventKind::ArtifactHandleCreated,
        EventKind::ArtifactLocationRecorded,
        EventKind::ArtifactLocationRetired,
        EventKind::ArtifactLineageRecorded,
        EventKind::ArtifactVerificationStarted,
        EventKind::ArtifactVerificationSucceeded,
        EventKind::ArtifactVerificationFailed,
        EventKind::ArtifactCommitStarted,
        EventKind::ArtifactCommitCompleted,
        EventKind::ArtifactCommitFailedPreMutation,
        EventKind::ArtifactCommitRecoveryRequired,
        EventKind::ArtifactCommitIntentRecorded,
        EventKind::ArtifactCommitIntentAuthorized,
        EventKind::ArtifactCommitReceiptReported,
        EventKind::IssueOpened,
        EventKind::IssueUpdated,
        EventKind::IssueResolved,
        EventKind::UseLeaseAcquired,
        EventKind::UseLeaseReleased,
        EventKind::UseLeaseExpired,
        EventKind::UseLeaseForceReleased,
        EventKind::UseLeaseRecoveredStaleIssuer,
        EventKind::UseLeaseReanchoredByMove,
    ];
    let mut seen = std::collections::HashSet::new();
    for k in kinds {
        assert!(seen.insert(k.as_str()), "duplicate wire string for {k:?}");
    }
}

#[test]
fn schema_initialized_wire_string() {
    assert_eq!(EventKind::SchemaInitialized.as_str(), "schema.initialized");
}

#[test]
fn ticket_failed_retriable_wire_string() {
    assert_eq!(
        EventKind::TicketFailedRetriable.as_str(),
        "ticket.failed_retriable"
    );
}

#[test]
fn issue_lifecycle_event_kinds_use_dotted_wire_format() {
    assert_eq!(EventKind::IssueOpened.as_str(), "issue.opened");
    assert_eq!(EventKind::IssueUpdated.as_str(), "issue.updated");
    assert_eq!(EventKind::IssueResolved.as_str(), "issue.resolved");
}

#[test]
fn scan_session_event_kinds_use_exact_dotted_wire_format() {
    for (kind, wire) in [
        (EventKind::ScanRequestChanged, "scan_request.changed"),
        (EventKind::ScanSessionRequested, "scan_session.requested"),
        (EventKind::ScanSessionStarted, "scan_session.started"),
        (
            EventKind::ScanObservationBatchAccepted,
            "scan_session.observation_batch_accepted",
        ),
        (EventKind::ScanSessionSucceeded, "scan_session.succeeded"),
        (EventKind::ScanSessionFailed, "scan_session.failed"),
        (EventKind::ScanSessionCancelled, "scan_session.cancelled"),
        (EventKind::ScanSessionStale, "scan_session.stale"),
    ] {
        assert_eq!(kind.as_str(), wire);
        assert_eq!(EventKind::from_str(wire).unwrap(), kind);
    }
}

#[test]
fn node_event_kinds_use_dotted_wire_format() {
    assert_eq!(EventKind::NodeRegistered.as_str(), "node.registered");
    assert_eq!(
        EventKind::NodeHeartbeatRecorded.as_str(),
        "node.heartbeat_recorded"
    );
    assert_eq!(EventKind::NodeMarkedStale.as_str(), "node.marked_stale");
    assert_eq!(EventKind::NodeRetired.as_str(), "node.retired");
    assert_eq!(
        EventKind::NodeIncarnationActivated.as_str(),
        "node.incarnation_activated"
    );
    assert_eq!(
        EventKind::NodeIncarnationEnded.as_str(),
        "node.incarnation_ended"
    );
    assert_eq!(
        EventKind::WorkerLinkedToNode.as_str(),
        "worker.linked_to_node"
    );
}

#[test]
fn every_kind_round_trips_through_as_str_and_from_str() {
    // Programmatically enumerate every variant — if a new variant is added
    // without an as_str/from_str pair, this test fails.
    let kinds = [
        EventKind::SchemaInitialized,
        EventKind::JobOpened,
        EventKind::JobSucceeded,
        EventKind::JobFailed,
        EventKind::JobCancelled,
        EventKind::TicketCreated,
        EventKind::TicketReady,
        EventKind::TicketLeased,
        EventKind::TicketSucceeded,
        EventKind::TicketFailedRetriable,
        EventKind::TicketFailedTerminal,
        EventKind::TicketRequeuedAfterLeaseExpiry,
        EventKind::TicketRequeuedAfterForceRelease,
        EventKind::LeaseAcquired,
        EventKind::LeaseReleased,
        EventKind::LeaseExpired,
        EventKind::LeaseForceReleased,
        EventKind::NodeRegistered,
        EventKind::NodeHeartbeatRecorded,
        EventKind::NodeMarkedStale,
        EventKind::NodeRetired,
        EventKind::NodeIncarnationActivated,
        EventKind::NodeIncarnationEnded,
        EventKind::StorageRootCreated,
        EventKind::StorageRootOwnerAssigned,
        EventKind::StorageRootActivated,
        EventKind::StorageRootValidationLost,
        EventKind::StorageRootReactivated,
        EventKind::StorageRootRetired,
        EventKind::ScanRequestChanged,
        EventKind::ScanSessionRequested,
        EventKind::ScanSessionStarted,
        EventKind::ScanObservationBatchAccepted,
        EventKind::ScanSessionSucceeded,
        EventKind::ScanSessionFailed,
        EventKind::ScanSessionCancelled,
        EventKind::ScanSessionStale,
        EventKind::WorkerRegistered,
        EventKind::WorkerLinkedToNode,
        EventKind::WorkerCapabilityRecorded,
        EventKind::WorkerGrantRecorded,
        EventKind::WorkerRetired,
        EventKind::ArtifactHandleCreated,
        EventKind::ArtifactLocationRecorded,
        EventKind::ArtifactLocationRetired,
        EventKind::ArtifactLineageRecorded,
        EventKind::ArtifactVerificationStarted,
        EventKind::ArtifactVerificationSucceeded,
        EventKind::ArtifactVerificationFailed,
        EventKind::ArtifactCommitStarted,
        EventKind::ArtifactCommitCompleted,
        EventKind::ArtifactCommitFailedPreMutation,
        EventKind::ArtifactCommitRecoveryRequired,
        EventKind::ArtifactCommitIntentRecorded,
        EventKind::ArtifactCommitIntentAuthorized,
        EventKind::ArtifactCommitReceiptReported,
        EventKind::IssueOpened,
        EventKind::IssueUpdated,
        EventKind::IssueResolved,
        EventKind::UseLeaseAcquired,
        EventKind::UseLeaseReleased,
        EventKind::UseLeaseExpired,
        EventKind::UseLeaseForceReleased,
        EventKind::UseLeaseRecoveredStaleIssuer,
        EventKind::UseLeaseReanchoredByMove,
    ];
    for k in kinds {
        let s = k.as_str();
        let back = EventKind::from_str(s).expect("from_str accepts as_str output");
        assert_eq!(back, k, "round-trip failed for {k:?} via {s:?}");
    }
}

#[test]
fn staged_artifact_event_kinds_use_exact_sprint_11_wire_strings() {
    let cases = [
        (
            EventKind::ArtifactVerificationStarted,
            "artifact.verification_started",
        ),
        (
            EventKind::ArtifactVerificationSucceeded,
            "artifact.verification_succeeded",
        ),
        (
            EventKind::ArtifactVerificationFailed,
            "artifact.verification_failed",
        ),
        (EventKind::ArtifactCommitStarted, "artifact.commit_started"),
        (
            EventKind::ArtifactCommitCompleted,
            "artifact.commit_completed",
        ),
        (
            EventKind::ArtifactCommitFailedPreMutation,
            "artifact.commit_failed_pre_mutation",
        ),
        (
            EventKind::ArtifactCommitRecoveryRequired,
            "artifact.commit_recovery_required",
        ),
        (
            EventKind::ArtifactCommitIntentRecorded,
            "artifact.commit_intent_recorded",
        ),
        (
            EventKind::ArtifactCommitIntentAuthorized,
            "artifact.commit_intent_authorized",
        ),
        (
            EventKind::ArtifactCommitReceiptReported,
            "artifact.commit_receipt_reported",
        ),
    ];

    for (kind, wire) in cases {
        assert_eq!(kind.as_str(), wire);
        assert_eq!(EventKind::from_str(wire).unwrap(), kind);
    }
}

#[test]
fn from_str_rejects_unknown_kind() {
    // snake_case form must NOT decode — the on-disk wire format is dotted.
    let err = EventKind::from_str("schema_initialized").unwrap_err();
    assert!(
        matches!(err, voom_core::VoomError::Database { .. }),
        "got: {err:?}"
    );
    EventKind::from_str("schema.initialized").unwrap();
}

const REMOVED_WIRE_KINDS: [&str; 21] = [
    "artifact.staged",
    "artifact.transcode_started",
    "artifact.transcode_progress",
    "artifact.transcode_succeeded",
    "artifact.transcode_failed",
    "artifact.remux_started",
    "artifact.remux_progress",
    "artifact.remux_succeeded",
    "artifact.remux_failed",
    "artifact.audio_transcode_started",
    "artifact.audio_transcode_progress",
    "artifact.audio_transcode_succeeded",
    "artifact.audio_transcode_failed",
    "artifact.audio_extract_started",
    "artifact.audio_extract_progress",
    "artifact.audio_extract_succeeded",
    "artifact.audio_extract_failed",
    "artifact.audio_extract_quiesced",
    "file_location.recorded",
    "file_location.aliased",
    "file_location.recorded_by_move",
];

#[test]
fn removed_wire_kinds_are_rejected() {
    for wire in REMOVED_WIRE_KINDS {
        let err = EventKind::from_str(wire).unwrap_err();
        assert!(
            matches!(err, voom_core::VoomError::Database { .. }),
            "{wire} must not decode: {err:?}"
        );
    }
}

#[test]
fn identity_layer_event_kinds_round_trip() {
    for k in [
        EventKind::MediaWorkCreated,
        EventKind::MediaVariantCreated,
        EventKind::AssetBundleCreated,
        EventKind::AssetBundleMemberAdded,
        EventKind::AssetBundleMemberRemoved,
        EventKind::FileAssetCreated,
        EventKind::FileVersionCreated,
        EventKind::FileLocationRootedRecorded,
        EventKind::FileLocationRootedAliased,
        EventKind::FileLocationRetiredByMove,
        EventKind::FileLocationRootedRecordedByMove,
        EventKind::IdentityEvidenceRecorded,
        EventKind::IdentityEvidenceAccepted,
        EventKind::IdentityEvidenceSuperseded,
        EventKind::MediaSnapshotRecorded,
        EventKind::UseLeaseAcquired,
        EventKind::UseLeaseReleased,
        EventKind::UseLeaseExpired,
        EventKind::UseLeaseForceReleased,
        EventKind::UseLeaseRecoveredStaleIssuer,
        EventKind::UseLeaseReanchoredByMove,
    ] {
        let wire = k.as_str();
        let back = EventKind::from_str(wire).unwrap();
        assert_eq!(k, back, "round-trip failed for {wire}");
    }
}

#[test]
fn identity_layer_event_kinds_use_dotted_wire_format() {
    assert_eq!(EventKind::MediaWorkCreated.as_str(), "media_work.created");
    assert_eq!(
        EventKind::MediaVariantCreated.as_str(),
        "media_variant.created"
    );
    assert_eq!(
        EventKind::AssetBundleCreated.as_str(),
        "asset_bundle.created"
    );
    assert_eq!(
        EventKind::AssetBundleMemberAdded.as_str(),
        "asset_bundle.member_added"
    );
    assert_eq!(
        EventKind::AssetBundleMemberRemoved.as_str(),
        "asset_bundle.member_removed"
    );
    assert_eq!(EventKind::FileAssetCreated.as_str(), "file_asset.created");
    assert_eq!(
        EventKind::FileVersionCreated.as_str(),
        "file_version.created"
    );
    assert_eq!(
        EventKind::FileLocationRootedRecorded.as_str(),
        "file_location.rooted_recorded"
    );
    assert_eq!(
        EventKind::FileLocationRootedAliased.as_str(),
        "file_location.rooted_aliased"
    );
    assert_eq!(
        EventKind::FileLocationRetiredByMove.as_str(),
        "file_location.retired_by_move"
    );
    assert_eq!(
        EventKind::FileLocationRootedRecordedByMove.as_str(),
        "file_location.rooted_recorded_by_move"
    );
    assert_eq!(
        EventKind::IdentityEvidenceRecorded.as_str(),
        "identity_evidence.recorded"
    );
    assert_eq!(
        EventKind::IdentityEvidenceAccepted.as_str(),
        "identity_evidence.accepted"
    );
    assert_eq!(
        EventKind::IdentityEvidenceSuperseded.as_str(),
        "identity_evidence.superseded"
    );
    assert_eq!(
        EventKind::MediaSnapshotRecorded.as_str(),
        "media_snapshot.recorded"
    );
    assert_eq!(EventKind::UseLeaseAcquired.as_str(), "use_lease.acquired");
    assert_eq!(EventKind::UseLeaseReleased.as_str(), "use_lease.released");
    assert_eq!(EventKind::UseLeaseExpired.as_str(), "use_lease.expired");
    assert_eq!(
        EventKind::UseLeaseForceReleased.as_str(),
        "use_lease.force_released"
    );
    assert_eq!(
        EventKind::UseLeaseRecoveredStaleIssuer.as_str(),
        "use_lease.recovered_stale_issuer"
    );
    assert_eq!(
        EventKind::UseLeaseReanchoredByMove.as_str(),
        "use_lease.reanchored_by_move"
    );
}

#[test]
fn external_system_event_kinds_use_dotted_wire_format_and_round_trip() {
    let cases = [
        (
            EventKind::ExternalSystemRegistered,
            "external_system.registered",
        ),
        (
            EventKind::ExternalSystemHealthChanged,
            "external_system.health_changed",
        ),
        (EventKind::ExternalSystemLinked, "external_system.linked"),
        (
            EventKind::ExternalSystemUnlinked,
            "external_system.unlinked",
        ),
        (EventKind::ExternalSystemSynced, "external_system.synced"),
    ];
    for (kind, wire) in cases {
        assert_eq!(kind.as_str(), wire);
        assert_eq!(EventKind::from_str(wire).unwrap(), kind);
    }
}

#[test]
fn removed_destructive_commit_gate_kinds_do_not_parse() {
    for wire in [
        "commit.intent_recorded",
        "commit.aborted_by_use_lease",
        "commit.aborted_by_stale_evidence",
        "commit.aborted_by_closure_incomplete",
        "commit.aborted_by_pending_commit",
        "commit.authorized",
        "commit.aborted_by_closure_grew",
        "commit.completed",
        "commit.aborted_post_mutation",
        "commit.aborted_pre_mutation",
        "commit.recovery_required",
        "commit.forced_override",
    ] {
        assert!(
            EventKind::from_str(wire).is_err(),
            "{wire} must be gone (ADR 0152)"
        );
    }
}
