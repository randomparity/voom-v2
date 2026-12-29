use serde_json::json;

use super::*;
use crate::wire::ndjson::MAX_FRAME_BYTES;

fn jpeg(bytes: usize) -> Vec<u8> {
    let mut file = vec![0xff, 0xd8, 0xff];
    file.resize(bytes, 7);
    file
}

#[test]
fn the_largest_pictures_fit_into_a_result() {
    let largest = JpegPicture::new(&jpeg(MOST_PICTURE_BYTES)).unwrap();
    let result = TakePicturesResult {
        original: largest.clone(),
        converted: largest,
    };
    let text = serde_json::to_string(&result).unwrap();
    // The frame around a result has less than 1 KiB.
    assert!(text.len() + 1024 < MAX_FRAME_BYTES, "{}", text.len());
    assert_eq!(
        serde_json::from_str::<TakePicturesResult>(&text).unwrap(),
        result
    );
}

#[test]
fn only_small_jpeg_files_are_pictures() {
    let too_large = STANDARD.encode(jpeg(MOST_PICTURE_BYTES + 1));
    for (text, reason) in [
        (too_large.as_str(), "22529 bytes, and 22528 are allowed"),
        ("PHN2Zz4=", "no JPEG file"),
        ("/9j/\"><script>", "no base64"),
        ("", "no JPEG file"),
    ] {
        let error = serde_json::from_value::<JpegPicture>(json!(text)).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}
