use serde_json::json;

use super::*;

fn tag(record: u64) -> ConversionTag {
    ConversionTag {
        policy: Some("movies v3".to_owned()),
        record,
        source_encoder: None,
    }
}

fn tags(value: Value) -> Map<String, Value> {
    let Value::Object(tags) = value else {
        unreachable!("tags are an object");
    };
    tags
}

#[test]
fn values_that_are_not_known_are_left_out() {
    let without_policy = ConversionTag {
        policy: None,
        ..tag(7)
    };

    assert_eq!(
        without_policy.entries("1.0", None),
        [
            ("VOOM_VERSION", "1.0".to_owned()),
            ("VOOM_RECORD", "7".to_owned())
        ]
    );
}

#[test]
fn grouping_keeps_other_text_and_replaces_earlier_entries() {
    let first = grouping_with_entries(Some("Box; set"), &tag(7).entries("1.0", Some("a; b")));
    assert_eq!(
        first,
        "Box; set; VOOM_VERSION=1.0; VOOM_POLICY=movies v3; VOOM_ENCODER=a; b; VOOM_RECORD=7"
    );

    let edited = format!("{first}; seen");
    let second = grouping_with_entries(Some(&edited), &tag(8).entries("1.1", None));

    assert_eq!(
        second,
        "Box; set; seen; VOOM_VERSION=1.1; VOOM_POLICY=movies v3; VOOM_RECORD=8"
    );
    assert_eq!(grouping_without_entries(&second), "Box; set; seen");
}

#[test]
fn text_that_only_looks_like_the_start_of_an_entry_stays() {
    for text in ["VOOM_VERSION=1.0", "Trilogie é", ""] {
        assert_eq!(grouping_without_entries(text), text);
    }
    assert_eq!(
        grouping_with_entries(Some(""), &tag(7).entries("1.0", None)),
        "VOOM_VERSION=1.0; VOOM_POLICY=movies v3; VOOM_RECORD=7"
    );
}

#[test]
fn the_encoder_is_found_in_matroska_and_in_mp4() {
    let grouping = grouping_with_entries(None, &tag(7).entries("1.0", Some("libx265 crf=20")));

    for tags in [
        tags(json!({"VOOM_ENCODER": "libx265 crf=20"})),
        tags(json!({"grouping": grouping})),
        tags(json!({"GROUPING": grouping})),
    ] {
        assert_eq!(encoder_from_tags(&tags).as_deref(), Some("libx265 crf=20"));
    }
    assert_eq!(
        encoder_from_tags(&tags(json!({
            "grouping": grouping_with_entries(None, &tag(7).entries("1.0", None))
        }))),
        None
    );
}
