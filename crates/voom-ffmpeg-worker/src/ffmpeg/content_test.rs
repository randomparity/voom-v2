use super::*;

fn stream(kind: StreamKind, frames: u64, start_ms: i64, end_ms: i64) -> StreamContent {
    StreamContent {
        kind,
        frames,
        start_ms,
        end_ms,
    }
}

/// One minute of video with 25 frames per second, and its audio.
fn minute() -> FileContent {
    FileContent {
        stated_ms: Some(60_020),
        errors: 0,
        first_error: None,
        streams: vec![
            stream(StreamKind::Video, 1500, 0, 60_000),
            stream(StreamKind::Audio, 2813, 0, 60_020),
        ],
    }
}

fn listing(lines: &str) -> Vec<StreamContent> {
    let mut listing = Listing::default();
    for line in lines.lines() {
        listing.add(line);
    }
    listing.streams()
}

#[test]
fn a_listing_gives_the_frames_and_the_times_of_each_stream() {
    let streams = listing(
        "#software: Lavf62.3.100\n\
         #tb 0: 1/1000\n#media_type 0: video\n#codec_id 0: hevc\n#dimensions 0: 1920x1080\n\
         #tb 1: 1/48000\n#media_type 1: audio\n#sample_rate 1: 48000\n\
         0,        -80,          0,       40,    47120, 0x12345678\n\
         1,          0,          0,     1536,     1536, 0x12345678\n\
         0,        -40,        120,       40,     1200, 0x12345678, F=0x0\n\
         0,          0,         40,       40,     1200, 0x12345678, F=0x0\n",
    );

    assert_eq!(
        streams,
        [
            stream(StreamKind::Video, 3, 0, 160),
            stream(StreamKind::Audio, 1, 0, 32),
        ]
    );
}

#[test]
fn a_packet_without_a_presentation_time_counts_with_its_decoding_time() {
    let streams = listing(
        "#tb 0: 1/1000\n#media_type 0: video\n\
         0, 41, -9223372036854775808, 42, 100, 0x12345678\n\
         0, -9223372036854775808, -9223372036854775808, 42, 100, 0x12345678\n",
    );

    assert_eq!(streams, [stream(StreamKind::Video, 2, 41, 83)]);
}

#[test]
fn an_unreadable_listing_line_is_not_counted() {
    let streams = listing("#tb 0: 1/1000\n#media_type 0: video\nx, 1, 1\n7, 1, 1, 1, 1\n\n#\n");

    assert_eq!(streams, [stream(StreamKind::Video, 0, 0, 0)]);
}

#[test]
fn a_stated_length_is_read_in_milliseconds() {
    assert_eq!(milliseconds("1291.250000\n"), Some(1_291_250));
    assert_eq!(milliseconds("0.000000\n"), None);
    assert_eq!(milliseconds("N/A\n"), None);
    assert_eq!(milliseconds(""), None);
}

#[test]
fn a_complete_original_has_no_problems() {
    assert_eq!(original_problems(&minute()), Vec::<String>::new());
}

#[test]
fn an_original_that_ends_before_its_stated_length_is_cut() {
    let mut original = minute();
    original.stated_ms = Some(90_500);

    assert_eq!(
        original_problems(&original),
        ["the original is cut: it states a length of 90.500 s, but its content ends at 60.020 s"]
    );
}

#[test]
fn the_tolerance_for_a_cut_original_is_half_a_second() {
    let mut original = minute();
    original.stated_ms = Some(60_520);
    assert_eq!(original_problems(&original).len(), 0);

    original.stated_ms = Some(60_521);
    assert_eq!(original_problems(&original).len(), 1);
}

#[test]
fn an_original_without_a_length_or_without_streams_cannot_be_judged() {
    let mut original = minute();
    original.stated_ms = None;
    assert_eq!(
        original_problems(&original),
        ["the original does not state its length"]
    );

    original = minute();
    original.streams.clear();
    assert_eq!(
        original_problems(&original),
        ["the original has no video, audio or subtitles"]
    );
}

#[test]
fn an_error_while_reading_the_original_is_a_problem() {
    let mut original = minute();
    original.errors = 3;
    original.first_error = Some("invalid data".to_owned());

    assert_eq!(
        original_problems(&original),
        ["the original is damaged: reading it gave 3 errors, the first is: invalid data"]
    );
}

#[test]
fn an_equal_finished_file_has_no_problems() {
    assert_eq!(
        finished_problems(&minute(), &minute()),
        Vec::<String>::new()
    );
}

#[test]
fn a_different_start_time_is_not_a_problem() {
    let mut original = minute();
    for stream in &mut original.streams {
        stream.start_ms += 3_000;
        stream.end_ms += 3_000;
    }

    assert_eq!(
        finished_problems(&minute(), &original),
        Vec::<String>::new()
    );
}

#[test]
fn a_decoding_error_in_the_finished_file_is_a_problem() {
    let mut finished = minute();
    finished.errors = 1;
    finished.first_error = Some("bad block".to_owned());

    assert_eq!(
        finished_problems(&finished, &minute()),
        ["decoding the finished file gave 1 errors, the first is: bad block"]
    );
}

#[test]
fn a_shorter_finished_file_is_a_problem_of_each_stream() {
    let mut finished = minute();
    finished.streams[0] = stream(StreamKind::Video, 1000, 0, 40_000);
    finished.streams[1] = stream(StreamKind::Audio, 1875, 0, 40_020);

    assert_eq!(
        finished_problems(&finished, &minute()),
        [
            "the video ends at 40.000 s, in the original at 60.000 s",
            "500 of the original's 1500 video frames are missing",
            "audio track 1 ends at 40.020 s, those of the original at 60.020 s",
        ]
    );
}

#[test]
fn frames_missing_in_the_middle_are_a_problem() {
    let mut finished = minute();
    finished.streams[0].frames = 1488;
    assert_eq!(
        finished_problems(&finished, &minute()),
        Vec::<String>::new()
    );

    finished.streams[0].frames = 1487;
    assert_eq!(
        finished_problems(&finished, &minute()),
        ["13 of the original's 1500 video frames are missing"]
    );
}

#[test]
fn a_missing_stream_is_a_problem() {
    let mut finished = minute();
    finished.streams.pop();
    assert_eq!(
        finished_problems(&finished, &minute()),
        ["the finished file has no audio, the original has"]
    );

    finished = minute();
    finished.streams.remove(0);
    assert_eq!(
        finished_problems(&finished, &minute()),
        ["the finished file has 0 video streams, the original 1"]
    );
}

/// A policy can keep only some audio tracks, or add one.
#[test]
fn each_audio_track_must_end_like_one_of_the_original() {
    let mut original = minute();
    original
        .streams
        .push(stream(StreamKind::Audio, 1000, 0, 30_000));
    let mut finished = minute();
    finished.streams[1].end_ms = 30_100;
    assert_eq!(
        finished_problems(&finished, &original),
        Vec::<String>::new()
    );

    finished.streams[1].end_ms = 45_000;
    assert_eq!(
        finished_problems(&finished, &original),
        ["audio track 1 ends at 45.000 s, those of the original at 60.020 s, 30.000 s"]
    );
}
