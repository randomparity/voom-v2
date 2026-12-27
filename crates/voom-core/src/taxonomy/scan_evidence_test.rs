use super::*;

const HASH: &str = "blake3:0000000000000000000000000000000000000000000000000000000000000000";

fn evidence(hash_source: Option<HashSource>) -> ScanObservationEvidence {
    ScanObservationEvidence {
        content_hash: HASH.to_owned(),
        size_bytes: 3,
        modified_at: "2026-10-30T00:00:00.000000000Z".to_owned(),
        file_key: Some(FileKeyFacts {
            dev: 1,
            ino: 2,
            nlink: 1,
        }),
        sidecars: Vec::new(),
        probe_snapshot: serde_json::json!({"format": "v1"}),
        hash_source,
    }
}

// G8: rows written with a recomputed hash must keep exactly the bytes the
// protocol-5 binary wrote, so a fleet downgrade can still read them.
#[test]
fn recomputed_evidence_encodes_without_hash_source() {
    let encoded = evidence(None).to_database_json().unwrap();
    assert_eq!(
        encoded,
        format!(
            "{{\"content_hash\":\"{HASH}\",\"size_bytes\":3,\
             \"modified_at\":\"2026-10-30T00:00:00.000000000Z\",\
             \"file_key\":{{\"dev\":1,\"ino\":2,\"nlink\":1}},\
             \"probe_snapshot\":{{\"format\":\"v1\"}}}}"
        )
    );
}

#[test]
fn reused_evidence_round_trips_through_the_database_form() {
    let encoded = evidence(Some(HashSource::Reused))
        .to_database_json()
        .unwrap();
    assert!(
        encoded.ends_with(",\"hash_source\":\"reused\"}"),
        "{encoded}"
    );
    assert_eq!(
        ScanObservationEvidence::parse_database(&encoded).unwrap(),
        evidence(Some(HashSource::Reused))
    );
}

#[test]
fn unknown_hash_source_is_a_database_error() {
    let encoded = format!(
        "{{\"content_hash\":\"{HASH}\",\"size_bytes\":3,\"modified_at\":\"t\",\
         \"probe_snapshot\":{{}},\"hash_source\":\"sampled\"}}"
    );
    assert!(ScanObservationEvidence::parse_database(&encoded).is_err());
}

fn inventory_member(path: &str, kind: Option<&str>) -> InventoryMember {
    InventoryMember {
        provider_relative_locator: crate::ProviderRelativeLocator::new(path.to_owned()).unwrap(),
        provider_object_identity: format!("object-{path}"),
        size_bytes: 1,
        modified_at: "2026-01-01T00:00:00Z".to_owned(),
        kind: kind.map(str::to_owned),
    }
}

#[test]
fn inventory_records_reject_unexpected_content_and_invalid_locators() {
    let group = InventoryGroup {
        primary: inventory_member("A/movie.mkv", None),
        sidecars: vec![
            inventory_member("B/movie.ogg", Some("external_audio")),
            inventory_member("B/movie.srt", Some("external_subtitle")),
        ],
    };
    group.validate().unwrap();
    let encoded = serde_json::to_value(&group).unwrap();
    assert_eq!(
        serde_json::from_value::<InventoryGroup>(encoded.clone()).unwrap(),
        group
    );
    for pointer in ["", "/primary", "/sidecars/0"] {
        let mut value = encoded.clone();
        value.pointer_mut(pointer).unwrap()["payload"] = true.into();
        assert!(serde_json::from_value::<InventoryGroup>(value).is_err());
    }
    let mut invalid = encoded;
    invalid["primary"]["provider_relative_locator"] = "../movie.mkv".into();
    assert!(serde_json::from_value::<InventoryGroup>(invalid).is_err());
}

#[test]
fn inventory_membership_is_bounded_and_unambiguous() {
    let mut group = InventoryGroup {
        primary: inventory_member("movie.mkv", None),
        sidecars: vec![],
    };
    group.validate().unwrap();
    group.sidecars = (0..MAX_EVIDENCE_SIDECARS)
        .map(|i| inventory_member(&format!("{i:03}.srt"), Some("external_subtitle")))
        .collect();
    group.validate().unwrap();
    group.sidecars.push(inventory_member("z.nfo", Some("nfo")));
    assert!(group.validate().is_err());
    group.sidecars.truncate(2);
    group.sidecars.swap(0, 1);
    assert!(group.validate().is_err());
    group.sidecars[1] = group.sidecars[0].clone();
    assert!(group.validate().is_err());
    for member in [
        inventory_member("movie.mkv", Some("trailer")),
        inventory_member("movie.nfo", None),
        inventory_member("movie.nfo", Some("unknown")),
        inventory_member("A/.VOOM-held/movie.nfo", Some("nfo")),
        InventoryMember {
            size_bytes: u64::MAX,
            ..inventory_member("p.jpg", Some("poster"))
        },
        InventoryMember {
            modified_at: "invalid".into(),
            ..inventory_member("p.jpg", Some("poster"))
        },
        InventoryMember {
            provider_object_identity: String::new(),
            ..inventory_member("p.jpg", Some("poster"))
        },
    ] {
        group.sidecars = vec![member];
        assert!(group.validate().is_err());
    }
    group.sidecars.clear();
    group.primary.kind = Some("poster".to_owned());
    assert!(group.validate().is_err());
}
