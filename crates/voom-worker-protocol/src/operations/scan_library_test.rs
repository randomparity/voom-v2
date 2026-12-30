use super::*;

use serde_json::json;

fn candidate(locator: &str) -> ScanCandidate {
    ScanCandidate {
        primary: primary_file(locator),
        sidecars: Vec::new(),
    }
}

fn primary_file(locator: &str) -> ScanCandidateFile {
    ScanCandidateFile {
        provider_relative_locator: locator.to_owned(),
        provider_object_identity: "dev=1;ino=2".to_owned(),
        size_bytes: 10,
        modified_at: "2026-08-22T00:00:00Z".to_owned(),
        kind: None,
    }
}

#[test]
fn request_round_trips_and_rejects_unknown_fields() {
    let request = ScanLibraryRequest {
        membership: None,
        scope: voom_core::ScanScope::Full,
        provider_locator: "/media/library".to_owned(),
        extension_allowlist: vec!["mkv".to_owned()],
        patterns: voom_core::ScanPatterns {
            include: Vec::new(),
            exclude: vec!["trash".to_owned()],
        },
    };
    let encoded = serde_json::to_value(&request).unwrap();
    assert_eq!(
        serde_json::from_value::<ScanLibraryRequest>(encoded).unwrap(),
        request
    );
    let mut unknown = serde_json::to_value(&request).unwrap();
    unknown
        .as_object_mut()
        .unwrap()
        .insert("surprise".to_owned(), json!(1));
    assert!(serde_json::from_value::<ScanLibraryRequest>(unknown).is_err());
}

#[test]
fn result_round_trips() {
    let result = ScanLibraryResult {
        discovered_count: 3,
        inventory_group_count: None,
        skipped_count: 1,
        unread: Vec::new(),
    };
    // Another version of the agent or the worker sends and takes a result without the list.
    let plain = json!({"discovered_count": 3, "skipped_count": 1});
    assert_eq!(serde_json::to_value(&result).unwrap(), plain);
    assert_eq!(
        serde_json::from_value::<ScanLibraryResult>(plain).unwrap(),
        result
    );
    let result = ScanLibraryResult {
        unread: vec![voom_core::ProviderRelativeLocator::new("locked".to_owned()).unwrap()],
        ..result
    };
    let decoded: ScanLibraryResult =
        serde_json::from_value(serde_json::to_value(&result).unwrap()).unwrap();
    assert_eq!(decoded, result);
}

#[test]
fn progress_round_trip_preserves_candidates_in_order() {
    let candidates = vec![candidate("a.mkv"), candidate("b/b.mkv")];
    let payload = encode_candidate_progress(&candidates).unwrap();
    assert_eq!(decode_candidate_progress(&payload).unwrap(), candidates);
}

#[test]
fn progress_decode_rejects_unknown_fields_and_shapes() {
    assert!(decode_candidate_progress(&json!({})).is_err());
    assert!(decode_candidate_progress(&json!({ "candidates": {}, "extra": 1 })).is_err());
    assert!(decode_candidate_progress(&json!({ "candidates": [{}] })).is_err());
    let mut with_extra = json!({ "candidates": [] });
    with_extra
        .as_object_mut()
        .unwrap()
        .insert("trailing".to_owned(), json!(true));
    assert!(decode_candidate_progress(&with_extra).is_err());
}

#[test]
fn progress_encode_rejects_more_than_the_candidate_bound() {
    let oversized: Vec<ScanCandidate> = (0..=MAX_PROGRESS_CANDIDATES)
        .map(|index| candidate(&format!("f{index}.mkv")))
        .collect();
    let error = encode_candidate_progress(&oversized).unwrap_err();
    assert!(error.to_string().contains("candidate frame bound"));
}

#[test]
fn progress_encode_rejects_a_payload_over_the_byte_budget() {
    // One locator just over the 32 KiB budget in a single frame.
    let long_locator = "a".repeat(32 * 1024);
    let error = encode_candidate_progress(&[candidate(&long_locator)]).unwrap_err();
    assert!(error.to_string().contains("frame budget"));
}

#[test]
fn decode_rejects_an_oversized_serialized_payload_before_bounds() {
    let long_locator = "a".repeat(32 * 1024);
    let payload = json!({ "candidates": [candidate(&long_locator)] });
    assert!(decode_candidate_progress(&payload).is_err());
}

#[test]
fn sidecar_kind_rides_on_sidecar_entries_only() {
    let mut sidecar = primary_file("a.srt");
    sidecar.kind = Some("external_subtitle".to_owned());
    let group = ScanCandidate {
        primary: primary_file("a.mkv"),
        sidecars: vec![sidecar],
    };
    let payload = encode_candidate_progress(std::slice::from_ref(&group)).unwrap();
    assert_eq!(decode_candidate_progress(&payload).unwrap(), vec![group]);
}

#[test]
fn inventory_distinguishes_a_completed_singleton_walk_from_unreported_membership() {
    let wire = json!({"discovered_count":1,"skipped_count":0,"inventory_group_count":0});
    let parsed = serde_json::from_value::<ScanLibraryResult>(wire.clone());
    assert!(parsed.is_ok(), "{parsed:?}");
    assert_eq!(serde_json::to_value(parsed.unwrap()).unwrap(), wire);
}

#[test]
fn progress_decoder_enforces_count_even_when_the_bytes_fit() {
    let mut item = candidate("a");
    item.primary.modified_at.clear();
    item.primary.provider_object_identity.clear();
    let payload = json!({"candidates": vec![item; MAX_PROGRESS_CANDIDATES + 1]});
    assert!(serde_json::to_vec(&payload).unwrap().len() <= MAX_PROGRESS_PAYLOAD_BYTES);
    assert!(decode_candidate_progress(&payload).is_err());
}

#[test]
fn verification_carries_the_complete_typed_group() {
    let input = json!({
        "scope": {"verify": "movie.mkv"},
        "provider_locator": "/library",
        "extension_allowlist":["mkv"],
        "membership": candidate("movie.mkv")
    });
    let request = serde_json::from_value::<ScanLibraryRequest>(input.clone());
    assert!(request.is_ok(), "{request:?}");
    assert_eq!(
        serde_json::to_value(request.unwrap()).unwrap()["membership"],
        input["membership"]
    );
}
