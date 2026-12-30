use super::*;

use voom_worker_protocol::StreamContent;

const fn check(moving_groups: u32, film_groups: u32) -> FilmCheck {
    FilmCheck {
        moving_groups,
        film_groups,
    }
}

#[test]
fn groups_of_five_are_counted_wherever_the_repeat_is() {
    let film = [[4.0, 0.1, 5.0, 6.0, 5.0], [6.0, 5.0, 5.0, 0.1, 4.0]].concat();
    assert_eq!(count_groups(&film), check(2, 2));
    assert_eq!(count_groups(&[4.0, 5.0, 5.0, 6.0, 5.0]), check(1, 0));
    // Two repeats of five are 18 pictures per second, not film.
    assert_eq!(count_groups(&[4.0, 0.1, 5.0, 0.1, 5.0]), check(1, 0));
    // No motion, a cut, and an incomplete group.
    assert_eq!(count_groups(&[0.2, 0.0, 0.3, 0.2, 0.1]), check(0, 0));
    assert_eq!(count_groups(&[4.0, 0.1, 40.0, 6.0, 5.0]), check(0, 0));
    assert_eq!(count_groups(&[4.0, 0.1, 5.0, 6.0]), check(0, 0));
}

#[test]
fn the_first_frame_has_no_difference() {
    let printed = "frame:0    pts:0  pts_time:0\nlavfi.signalstats.YDIF=0\n\
                   frame:1    pts:1  pts_time:0.03\nlavfi.signalstats.YDIF=7.25\n";
    assert_eq!(differences(printed), [7.25]);
}

#[test]
fn pieces_come_from_all_of_a_long_video() {
    assert_eq!(piece_starts(119_999), [None]);
    let starts = piece_starts(120_000);
    assert_eq!(starts.len(), 12);
    assert_eq!(starts.first(), Some(&Some(5000)));
    // The last one ends with the video.
    assert_eq!(starts.last(), Some(&Some(115_000)));
}

#[test]
fn the_messages_of_ffmpeg_tell_how_many_pictures_the_film_has() {
    let log = |frames: usize| {
        format!(
            "[Parsed_fps_1 @ 0x1] 0 frames in, 0 frames out; 0 frames dropped, 0 frames duplicated.\n\
             [Parsed_fps_1 @ 0x2] 9 frames in, {frames} frames out; 1 frames dropped, 0 frames \
             duplicated.\n"
        )
    };
    // Measured with FFmpeg 9.0.3: the last frames stay when they are fewer than five.
    for (frames, pictures) in [
        (1, 1),
        (4, 4),
        (5, 4),
        (6, 5),
        (11, 9),
        (14, 12),
        (607, 486),
    ] {
        assert_eq!(pictures_made(&log(frames)), Some(pictures), "{frames}");
    }
    assert_eq!(pictures_made("nothing"), None);
}

#[test]
fn a_rounded_time_belongs_to_its_own_frame() {
    // Matroska rounds to milliseconds.
    for (time_us, frame) in [
        (0, 0),
        (33_000, 1),
        (67_000, 2),
        (1_001_000, 30),
        (-33_000, -1),
    ] {
        assert_eq!(frame_at(time_us), frame, "{time_us}");
    }
    assert_eq!(time_of(30), 1_001_000);
}

#[test]
fn a_rebuilt_file_needs_the_pictures_of_the_film() {
    let stream = |kind, frames| StreamContent {
        kind,
        frames,
        start_ms: 1000,
        end_ms: 1_002_000,
        pauses_ms: 0,
        pauses: Vec::new(),
    };
    let original = FileContent {
        streams: vec![
            stream(StreamKind::Video, 30_000),
            stream(StreamKind::Audio, 47_000),
        ],
        ..FileContent::default()
    };
    let expected = expected_content(&original);
    assert_eq!(expected.streams[0].frames, 24_000);
    assert_eq!(expected.streams[1], original.streams[1]);
}
