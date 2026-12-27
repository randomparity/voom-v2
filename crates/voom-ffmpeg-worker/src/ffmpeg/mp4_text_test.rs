use serde_json::json;

use super::*;

#[test]
fn only_a_name_without_a_title_becomes_the_title() {
    let title = |tags: Value| {
        let stream = json!({"codec_type": "subtitle", "codec_name": "mov_text", "tags": tags});
        let expected = in_matroska(&stream)["tags"]["title"].clone();
        assert_eq!(super::title(&stream).as_deref(), expected.as_str());
        let [track] = &tracks(&json!({"streams": [stream]}))[..] else {
            unreachable!("one track");
        };
        (track.name.clone(), expected)
    };
    assert_eq!(
        title(json!({"name": "Signs"})),
        (Some("Signs".to_owned()), json!("Signs"))
    );
    // FFmpeg writes no empty title.
    assert_eq!(title(json!({"name": ""})), (None, Value::Null));
    assert_eq!(title(Value::Null), (None, Value::Null));
    assert_eq!(
        title(json!({"name": "Signs", "title": "Songs"})),
        (None, json!("Songs"))
    );
}

#[test]
fn names_count_per_kind_and_leave_covers_out() {
    let stream = |kind: &str, name: Option<&str>, cover: u8| {
        json!({
            "codec_type": kind,
            "codec_name": "any",
            "tags": {"name": name},
            "disposition": {"attached_pic": cover},
        })
    };
    let probe = json!({"streams": [
        stream("video", Some("Cover"), 1),
        stream("video", Some("Film"), 0),
        stream("audio", None, 0),
        stream("audio", Some("Commentary"), 0),
        stream("data", Some("Chapters"), 0),
        stream("video", Some("Second angle"), 0),
    ]});
    assert_eq!(
        track_args(&tracks(&probe), "mkv"),
        [
            "-metadata:s:v:0",
            "title=Film",
            "-metadata:s:a:1",
            "title=Commentary",
            "-metadata:s:v:1",
            "title=Second angle",
        ]
    );
    // A video step puts the cover where the second video track would be.
    assert_eq!(
        track_args(&tracks_with_one_video(&probe), "mp4"),
        [
            "-metadata:s:v:0",
            "title=Film",
            "-metadata:s:a:1",
            "title=Commentary",
        ]
    );
}
