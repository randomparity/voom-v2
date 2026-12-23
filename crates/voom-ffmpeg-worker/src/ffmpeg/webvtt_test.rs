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

const ONE: &str = "\n00000000: 6f6e 650a 0a74 776f                      one..two\n";

#[test]
fn document_keeps_every_text_line_and_the_timing() {
    let packets = json!({"packets": [
        {"pts_time": "0.500000", "data": ONE},
        {"pts_time": "3661.500000", "duration_time": "1.250000", "data": ONE},
    ]});

    assert_eq!(
        srt_document(&packets).unwrap(),
        "1\n01:01:01,500 --> 01:01:02,750\none\ntwo\n\n",
        "a cue without a duration is never shown"
    );
    assert_eq!(srt_document(&json!({"packets": []})).unwrap(), "");
}

#[test]
fn text_is_kept_apart_from_webvtt_markup() {
    for (cue, expected) in [
        ("{laughs} C:\\path \\N \\h", "{laughs} C:\\path \\N \\h"),
        ("<i.loud>Hi</i> <v Ann>there</v>", "<i>Hi</i> there"),
        ("<c.yellow>a</c><00:00:01.000>b <lang en>c</lang>", "ab c"),
        ("5 < 6 and 7 > 3, a <b", "5 < 6 and 7 > 3, a <b"),
        ("5<6 and 7>3", "5<6 and 7>3"),
        ("I <3 you -> bye", "I <3 you -> bye"),
        ("a <b and c> d", "a <b and c> d"),
        ("<<sighs>> <i>ok</i>", "<<sighs>> <i>ok</i>"),
        ("one\0 two\0", "one two"),
        (
            "00:00:05,000 --&gt; 00:00:06,000\na --> b",
            "00:00:05,000 --\u{2060}> 00:00:06,000\na --> b",
        ),
        ("a & b&nbsp;c", "a & b\u{a0}c"),
        ("&amp;&lt;&gt;&quot;&apos;", "&<>\"'"),
        ("10&nbsp;000 &#169; &#xA9;", "10\u{a0}000 \u{a9} \u{a9}"),
        ("&amp;lt; Q&A; &#10; &#xD800;", "&lt; Q&A; &#10; &#xD800;"),
        ("one\r\n \r\n\u{266a} two", "one\n\u{266a} two"),
        ("<v Ann></v>", ""),
    ] {
        assert_eq!(srt_text(cue), expected, "{cue}");
    }
}

#[test]
fn a_large_cue_of_unfinished_markup_is_read_in_linear_time() {
    for mark in ["<", "&"] {
        let cue = mark.repeat(4_000_000);
        let started = std::time::Instant::now();
        assert_eq!(srt_text(&cue), cue);
        // Searching the rest of the cue at each mark would take minutes.
        assert!(started.elapsed().as_secs() < 30, "{mark}");
    }
}

#[test]
fn a_track_without_usable_timing_or_text_is_refused() {
    for packet in [
        json!({"pts_time": "1.0", "data": ONE}),
        json!({"duration_time": "1.0", "data": ONE}),
        json!({"pts_time": "-1.0", "duration_time": "1.0", "data": ONE}),
        json!({"pts_time": "1.0", "duration_time": "1.0"}),
    ] {
        let probe = json!({"packets": [packet]});
        assert!(srt_document(&probe).is_err(), "{probe}");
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
