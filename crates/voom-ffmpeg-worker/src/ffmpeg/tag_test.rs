use serde_json::json;

use super::*;

fn tag() -> ConversionTag {
    ConversionTag {
        policy: Some("movies v3".to_owned()),
        record: 42,
        source_encoder: None,
    }
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn values(args: &[String]) -> Vec<&str> {
    assert!(args.iter().step_by(2).all(|arg| arg == "-metadata"));
    args.iter().skip(1).step_by(2).map(String::as_str).collect()
}

const VERSION_ENTRY: &str = concat!("VOOM_VERSION=", env!("CARGO_PKG_VERSION"));

#[test]
fn a_new_encode_is_described_by_its_encoder_arguments() {
    let codec = os(&["-c:v", "libx265", "-crf", "20", "-profile:v", "main10"]);
    let args = tag_args(
        Some(&tag()),
        &SourceTags::NONE,
        &VideoOrigin::Encoded(&codec),
        "mkv",
    );
    assert_eq!(
        values(&args),
        [
            VERSION_ENTRY,
            "VOOM_POLICY=movies v3",
            "VOOM_ENCODER=libx265 crf=20 profile=main10",
            "VOOM_RECORD=42",
        ]
    );
}

#[test]
fn copied_video_keeps_its_encoder_and_extracted_audio_loses_it() {
    let source = SourceTags::from_probe(&json!({"format": {"tags": {
        "VOOM_ENCODER": "libx265 crf=18", "VOOM_RECORD": "7"
    }}}));
    let copied = tag_args(Some(&tag()), &source, &VideoOrigin::Copied, "mkv");
    assert!(values(&copied).contains(&"VOOM_ENCODER=libx265 crf=18"));
    let audio = tag_args(Some(&tag()), &source, &VideoOrigin::NoVideo, "ogg");
    assert!(values(&audio).contains(&"VOOM_ENCODER="));
}

#[test]
fn mp4_keeps_other_grouping_text_and_replaces_the_earlier_entries() {
    let source = SourceTags::from_probe(&json!({"format": {"tags": {
        "grouping": "Trilogy; VOOM_VERSION=0.1; VOOM_ENCODER=libx265 crf=18; VOOM_RECORD=7"
    }}}));
    let mp4 = tag_args(Some(&tag()), &source, &VideoOrigin::Copied, "mp4");
    let expected = format!(
        "grouping=Trilogy; {VERSION_ENTRY}; VOOM_POLICY=movies v3; \
         VOOM_ENCODER=libx265 crf=18; VOOM_RECORD=42"
    );
    assert_eq!(values(&mp4), [expected.as_str()]);

    let mkv = tag_args(Some(&tag()), &source, &VideoOrigin::Copied, "mkv");
    assert!(values(&mkv).contains(&"grouping=Trilogy"));
}

#[test]
fn nothing_is_written_without_a_tag() {
    assert!(tag_args(None, &SourceTags::NONE, &VideoOrigin::Copied, "mkv").is_empty());
}
