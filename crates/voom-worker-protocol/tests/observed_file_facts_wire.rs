#![expect(
    clippy::unwrap_used,
    reason = "wire tests fail loudly on malformed fixtures"
)]
//! Pins the JSON wire form shared by every operation that carries observed file facts.

use serde::Serialize;
use serde::de::DeserializeOwned;
use voom_worker_protocol::ObservedFileFacts;

const FULL: &str = r#"{"size_bytes":42,"content_hash":"sha256:abc","modified_at":"2026-01-02T03:04:05Z","local_file_key":"dev:1:ino:2"}"#;
const MINIMAL: &str = r#"{"size_bytes":0,"content_hash":"sha256:def"}"#;
const EXPLICIT_NULLS: &str =
    r#"{"size_bytes":0,"content_hash":"sha256:def","modified_at":null,"local_file_key":null}"#;
const UNKNOWN_FIELD: &str = r#"{"size_bytes":1,"content_hash":"h","extra":true}"#;

fn assert_wire<T: Serialize + DeserializeOwned>() {
    for golden in [FULL, MINIMAL] {
        let parsed: T = serde_json::from_str(golden).unwrap();
        assert_eq!(serde_json::to_string(&parsed).unwrap(), golden);
    }
    let nulls: T = serde_json::from_str(EXPLICIT_NULLS).unwrap();
    assert_eq!(serde_json::to_string(&nulls).unwrap(), MINIMAL);
    assert!(serde_json::from_str::<T>(UNKNOWN_FIELD).is_err());
}

#[test]
fn observed_file_facts_keeps_its_wire_form() {
    assert_wire::<ObservedFileFacts>();
}
