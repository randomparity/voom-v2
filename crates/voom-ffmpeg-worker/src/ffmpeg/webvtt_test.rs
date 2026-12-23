use serde_json::json;

use super::*;

#[test]
fn hex_dump_reads_full_and_short_lines() {
    let dump = "\n00000000: 4865 6c6c 6f20 3c69 3e74 6865 7265 3c2f  Hello <i>there</\n\
                00000010: 693e 0a                                  i>.\n";

    assert_eq!(parse_hex_dump(dump).unwrap(), b"Hello <i>there</i>\n");
    assert_eq!(parse_hex_dump("").unwrap(), b"");
}

#[test]
fn hex_dump_rejects_other_text() {
    for dump in ["no separator", "00000000: 486", "00000000: zz"] {
        assert!(parse_hex_dump(dump).is_err(), "{dump}");
    }
}

#[test]
fn document_keeps_every_text_line_and_the_timing() {
    let packets = json!({"packets": [
        {"pts_time": "3661.500000", "duration_time": "1.250000",
         "data": "\n00000000: 6f6e 650a 0a74 776f                      one..two\n"},
    ]});

    assert_eq!(
        String::from_utf8(webvtt_document(&packets).unwrap()).unwrap(),
        "WEBVTT\n\n01:01:01.500 --> 01:01:02.750\none\ntwo\n\n"
    );
}

#[test]
fn a_cue_without_timing_or_text_is_refused() {
    let data = "\n00000000: 6f6e 65                                  one\n";
    for packet in [
        json!({"duration_time": "1.0", "data": data}),
        json!({"pts_time": "1.0", "data": data}),
        json!({"pts_time": "-1.0", "duration_time": "1.0", "data": data}),
        json!({"pts_time": "1.0", "duration_time": "1.0"}),
    ] {
        let probe = json!({"packets": [packet]});
        assert!(webvtt_document(&probe).is_err(), "{probe}");
    }
}

#[test]
fn only_an_unnamed_codec_with_a_webvtt_header_is_converted() {
    let header = "\n00000000: 5745 4256 5454 0a                        WEBVTT.\n";
    assert!(is_webvtt(&json!({"extradata": header})).unwrap());
    assert!(is_webvtt(&json!({"codec_name": "unknown", "extradata": header})).unwrap());
    assert!(!is_webvtt(&json!({"codec_name": "webvtt", "extradata": header})).unwrap());
    assert!(!is_webvtt(&json!({})).unwrap());
    let other = "\n00000000: 6f74 6865 72                             other\n";
    assert!(!is_webvtt(&json!({"extradata": other})).unwrap());
}
