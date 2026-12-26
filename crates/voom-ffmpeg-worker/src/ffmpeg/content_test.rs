use super::*;
use crate::ffmpeg::ffmpeg_test_support::stub_bin;

fn stream(kind: StreamKind, frames: u64, start_ms: i64, end_ms: i64) -> StreamContent {
    StreamContent {
        kind,
        frames,
        start_ms,
        end_ms,
        pauses_ms: 0,
        pauses: Vec::new(),
    }
}

fn with_pauses(mut stream: StreamContent, pauses: &[(i64, i64)]) -> StreamContent {
    stream.pauses_ms = pauses.iter().map(|(from, to)| to - from).sum();
    stream.pauses = pauses.to_vec();
    stream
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
    listing_of(Reading::Packets, lines)
}

fn listing_of(reading: Reading, lines: &str) -> Vec<StreamContent> {
    let mut listing = Listing::new(reading);
    for line in lines.lines() {
        listing.add(line);
    }
    listing.finish()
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
fn a_packet_that_an_edit_list_hides_does_not_count() {
    let streams = listing(
        "#tb 0: 1/1000\n#media_type 0: video\n\
         0, -80, -40, 40, 100, 0x12345678, F=0x5\n\
         0, -40, 0, 40, 100, 0x12345678, F=0x0\n",
    );

    assert_eq!(streams, [stream(StreamKind::Video, 1, 0, 40)]);
}

#[test]
fn a_pause_in_a_decoded_audio_track_is_measured() {
    let lines = "#tb 0: 1/1000\n#media_type 0: audio\n\
         0, 0, 0, 100, 100, 0x12345678\n0, 150, 150, 100, 100, 0x12345678\n\
         0, 1250, 1250, 100, 100, 0x12345678\n";

    // 50 ms are not counted.
    let decoded = &listing_of(Reading::Decode, lines)[0];
    assert_eq!(
        (decoded.pauses_ms, &decoded.pauses[..]),
        (1000, &[(250, 1250)][..])
    );
    // Packets do not show every pause, so none is measured.
    assert_eq!(listing_of(Reading::Packets, lines)[0].pauses_ms, 0);
}

#[test]
fn the_stated_end_counts_from_the_start_except_in_matroska() {
    let end = |format, start, length| {
        end_in_header(&format!(
            "format_name={format}\nstart_time={start}\nduration={length}\n"
        ))
    };
    assert_eq!(end("mov,mp4", "30.000000", "12.500000"), Some(42_500));
    assert_eq!(end("mov,mp4", "-0.021000", "12.500000"), Some(12_479));
    assert_eq!(end("mpegts", "N/A", "12.500000"), Some(12_500));
    assert_eq!(end("matroska,webm", "30.000000", "42.500000"), Some(42_500));
    assert_eq!(end("mov,mp4", "0.000000", "0.000000"), None);
    assert_eq!(end("mov,mp4", "0.000000", "N/A"), None);
    assert_eq!(end_in_header(""), None);
}

#[test]
fn an_error_message_loses_its_memory_address() {
    assert_eq!(
        without_address("[h264 @ 0x55d0c8f2] bad block"),
        "[h264] bad block"
    );
    assert_eq!(
        without_address("[vist#0:2/mpeg4 @ 0x55d0] [dec:mpeg4 @ 0xc8f2] bad block"),
        "[vist#0:2/mpeg4] [dec:mpeg4] bad block"
    );
    assert_eq!(without_address("bad block"), "bad block");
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
        [
            "the original is cut: it states that it ends at 90.500 s, but its content ends at 60.020 s"
        ]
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
        ["the original is damaged: reading it gave errors (3), the first is: invalid data"]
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
        ["decoding the finished file gave errors (1), the first is: bad block"]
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
            "audio track 1 has sound from 0.000 s to 40.020 s, those of the original from 0.000 s to \
             60.020 s",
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
        [
            "audio track 1 has sound from 0.000 s to 45.000 s, those of the original from 0.000 s \
             to 60.020 s, from 0.000 s to 30.000 s"
        ]
    );
}

#[test]
fn audio_missing_at_the_start_or_in_the_middle_is_a_problem() {
    let mut finished = minute();
    let sound = finished.streams[1].clone();
    finished.streams[1] = with_pauses(sound.clone(), &[(20_000, 20_500)]);
    finished.streams[1].start_ms = 500;
    assert_eq!(
        finished_problems(&finished, &minute()),
        Vec::<String>::new()
    );

    finished.streams[1].start_ms = 501;
    assert_eq!(finished_problems(&finished, &minute()).len(), 1);

    finished.streams[1] = with_pauses(sound.clone(), &[(20_000, 20_501)]);
    assert_eq!(
        finished_problems(&finished, &minute()),
        [
            "audio track 1 has sound from 0.000 s to 60.020 s with pauses of 0.501 s, the \
             first at 20.000 s, those of the original from 0.000 s to 60.020 s (not the same pause \
             at 20.000 s)"
        ]
    );

    let mut original = minute();
    original.streams[1] = with_pauses(sound, &[(20_100, 20_101)]);
    assert_eq!(
        finished_problems(&finished, &original),
        Vec::<String>::new()
    );
}

/// The first track of the original is complete, the second has a pause of 30 seconds.
#[test]
fn pauses_of_one_track_do_not_excuse_a_loss_in_another() {
    let sound = minute().streams[1].clone();
    let comments = with_pauses(sound.clone(), &[(10_000, 40_000), (50_000, 51_000)]);
    let mut original = minute();
    original.streams.push(comments.clone());
    for (case, pauses, complete) in [
        ("no pause", vec![], true),
        (
            "the same pauses",
            vec![(10_000, 40_000), (50_000, 51_000)],
            true,
        ),
        (
            "edges a little off",
            vec![(9_800, 40_200), (50_000, 51_000)],
            true,
        ),
        ("a loss at another place", vec![(42_000, 45_000)], false),
        ("a loss within the pause", vec![(15_000, 25_000)], false),
        (
            "a loss besides the pauses",
            vec![(10_000, 43_000), (50_000, 51_000)],
            false,
        ),
    ] {
        let mut finished = minute();
        finished.streams[1] = with_pauses(sound.clone(), &pauses);
        let problems = finished_problems(&finished, &original);
        assert_eq!(problems.is_empty(), complete, "{case}: {problems:?}");
    }

    // Pauses that were all filled are no loss, even if every original track has some.
    original.streams[1] = with_pauses(sound.clone(), &[(20_000, 30_000)]);
    assert_eq!(
        finished_problems(&minute(), &original),
        Vec::<String>::new()
    );

    // With one original track there is no doubt, and a part of its pauses may be filled.
    original.streams.truncate(1);
    original.streams.push(comments);
    let mut finished = minute();
    finished.streams[1] = with_pauses(sound.clone(), &[(42_000, 45_000)]);
    assert_eq!(finished_problems(&finished, &original).len(), 1);
    finished.streams[1] = with_pauses(sound, &[(15_000, 25_000)]);
    assert_eq!(
        finished_problems(&finished, &original),
        Vec::<String>::new()
    );
}

#[test]
fn pauses_are_counted_from_the_first_picture() {
    let mut original = minute();
    original.streams[1] = with_pauses(original.streams[1].clone(), &[(10_000, 20_000)]);
    let mut finished = original.clone();
    for stream in &mut finished.streams {
        stream.start_ms += 5_000;
        stream.end_ms += 5_000;
    }
    finished.streams[1].pauses = vec![(15_000, 25_000)];
    assert_eq!(
        finished_problems(&finished, &original),
        Vec::<String>::new()
    );

    finished.streams[1].pauses = vec![(10_000, 20_000)];
    assert_eq!(finished_problems(&finished, &original).len(), 1);
}

/// A conversion can make a pause a packet shorter, so that it does not count as one any more.
#[test]
fn short_pauses_may_be_gone_from_a_complete_track() {
    let sound = minute().streams[1].clone();
    let short = |length| {
        (0..40)
            .map(|n| (n * 1_000, n * 1_000 + length))
            .collect::<Vec<_>>()
    };
    let mut original = minute();
    let mut finished = minute();
    original.streams.push(sound.clone());
    original.streams[1] = with_pauses(sound.clone(), &short(51));
    finished.streams[1] = with_pauses(sound.clone(), &short(51)[..20]);
    assert_eq!(
        finished_problems(&finished, &original),
        Vec::<String>::new()
    );

    original.streams[1] = with_pauses(sound.clone(), &short(101));
    finished.streams[1] = with_pauses(sound, &short(101)[..20]);
    assert_eq!(finished_problems(&finished, &original).len(), 1);
}

/// Each edge may be off, but not all of them in the same direction.
#[test]
fn pauses_may_not_be_longer_in_total() {
    let mut original = minute();
    let mut finished = minute();
    let sound = minute().streams[1].clone();
    original.streams[1] = with_pauses(sound.clone(), &[(10_000, 12_000)]);
    finished.streams[1] = with_pauses(sound, &[(9_600, 12_400)]);

    assert_eq!(finished_problems(&finished, &original).len(), 1);
}

/// Short pauses less than a second apart leave no time outside them.
#[test]
fn many_short_pauses_do_not_excuse_a_long_one() {
    let sound = minute().streams[1].clone();
    let short: Vec<_> = (0..100).map(|n| (n * 500, n * 500 + 80)).collect();
    let mut original = minute();
    original.streams[1] = with_pauses(sound.clone(), &short);
    let mut finished = original.clone();
    assert_eq!(
        finished_problems(&finished, &original),
        Vec::<String>::new()
    );

    // Three of the short pauses are close to it: 240 ms.
    finished.streams[1] = with_pauses(sound.clone(), &[(20_100, 20_840)]);
    assert_eq!(
        finished_problems(&finished, &original),
        Vec::<String>::new()
    );
    finished.streams[1] = with_pauses(sound.clone(), &[(20_100, 20_841)]);
    assert_eq!(finished_problems(&finished, &original).len(), 1);

    finished.streams[1] = with_pauses(sound, &[(20_000, 27_000)]);
    assert_eq!(finished_problems(&finished, &original).len(), 1);
}

#[test]
fn a_refusal_names_a_pause_that_differs() {
    let sound = minute().streams[1].clone();
    let mut original = minute();
    original.streams[1] = with_pauses(sound.clone(), &[(10_000, 12_000), (30_000, 32_000)]);
    original.streams.push(sound.clone());
    let mut finished = minute();
    for (pauses, place) in [
        (vec![(10_000, 12_000), (45_000, 47_000)], "45.000 s"),
        (vec![(10_000, 12_000)], "30.000 s"),
        (vec![(10_000, 12_000), (29_600, 32_400)], "29.600 s"),
    ] {
        finished.streams[1] = with_pauses(sound.clone(), &pauses);
        let problems = finished_problems(&finished, &original);
        let expected = format!(
            "from 0.000 s to 60.020 s with pauses of 4.000 s, the first at 10.000 s (not the same \
             pause at {place})"
        );
        assert!(problems[0].contains(&expected), "{problems:?}");
    }
}

#[test]
fn time_outside_other_pauses_is_counted_once() {
    // The two others are wider by 500 ms on each side, so they touch.
    let others = [(1_000, 2_000), (2_500, 4_000), (9_000, 9_100)];
    assert_eq!(outside(&[(0, 5_000)], &others), 500 + 500);
    assert_eq!(
        outside(&[(5_000, 6_000), (8_000, 10_000)], &others),
        1_000 + 900
    );
    assert_eq!(outside(&[(5_000, 6_000)], &[]), 1_000);
    // Another pause may lie wholly before or after, up to 500 ms away.
    assert_eq!(outside(&[(4_300, 4_400)], &others), 0);
    assert_eq!(outside(&[(8_700, 8_800)], &others), 0);
    assert_eq!(outside(&[], &others), 0);
}

#[test]
fn a_video_that_ends_later_is_a_problem() {
    let mut finished = minute();
    finished.streams[0].end_ms = 60_501;

    assert_eq!(
        finished_problems(&finished, &minute()),
        ["the video ends at 60.501 s, in the original at 60.000 s"]
    );
}

#[test]
fn of_two_decoded_pictures_for_the_same_time_one_counts() {
    let lines = "#tb 0: 1/1000\n#media_type 0: video\n\
         0, 0, 0, 40, 100, 0x12345678\n0, 0, 0, 40, 100, 0x12345678\n\
         0, 40, 40, 40, 100, 0x12345678\n";

    assert_eq!(listing_of(Reading::Decode, lines)[0].frames, 2);
    assert_eq!(listing_of(Reading::Packets, lines)[0].frames, 3);
}

/// It holds back seconds of decoded pictures otherwise: 871 MB instead of 211 MB for a 1080p film.
#[tokio::test]
async fn ffmpeg_does_not_wait_for_the_next_subtitle_while_it_decodes() {
    let dir = tempfile::tempdir().unwrap();
    let args = dir.path().join("args.txt");
    let script = format!("#!/bin/sh\nprintf '%s ' \"$@\" > '{}'\n", args.display());
    let ffmpeg = stub_bin(dir.path(), "ffmpeg", &script);
    let config = FfmpegConfig::new(
        ffmpeg,
        "ffprobe".into(),
        "test".to_owned(),
        crate::DEFAULT_PROCESS_TIMEOUT,
    );

    read_to_end(&config, Path::new("film.mkv"), Reading::Decode)
        .await
        .unwrap();

    let args = std::fs::read_to_string(args).unwrap();
    assert!(args.contains(" -max_interleave_delta 1 "), "{args}");
}
