use serde_json::json;

use super::*;

#[test]
fn only_a_name_without_a_title_becomes_the_title() {
    let title = |tags: Value| {
        let stream = json!({"codec_type": "subtitle", "codec_name": "mov_text", "tags": tags});
        let expected = in_matroska(&stream)["tags"]["title"].clone();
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
