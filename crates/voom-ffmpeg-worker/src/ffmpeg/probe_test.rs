use super::*;
use crate::ffmpeg::ffmpeg_test_support::stub_bin;
use crate::ffmpeg::{DEFAULT_PROCESS_TIMEOUT, FfmpegConfig};

#[tokio::test]
async fn input_probe_collects_forced_subtitle_ordinals() {
    let dir = tempfile::tempdir().unwrap();
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"},{\"codec_type\":\"subtitle\",\"disposition\":{\"forced\":0}},{\"codec_type\":\"audio\",\"disposition\":{\"forced\":1}},{\"codec_type\":\"subtitle\",\"disposition\":{\"forced\":1}}]}\nJSON\n",
    );
    let config = FfmpegConfig::new(
        dir.path().join("ffmpeg"),
        ffprobe,
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );

    let probe = probe_input(&config, &dir.path().join("input.mkv"))
        .await
        .unwrap();

    assert_eq!(probe.forced_subtitle_ordinals, [1]);
}

#[tokio::test]
async fn cover_art_input_probe_selects_primary_after_cover() {
    let dir = tempfile::tempdir().unwrap();
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        r#"#!/bin/sh
cat <<'JSON'
{"streams":[{"index":0,"codec_type":"video","codec_name":"mjpeg","width":16,"height":16,"pix_fmt":"rgb24","disposition":{"attached_pic":1}},{"index":1,"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p"}]}
JSON
"#,
    );
    let config = FfmpegConfig::new(
        dir.path().join("ffmpeg"),
        ffprobe,
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    let probe = probe_input(&config, &dir.path().join("input.mkv"))
        .await
        .unwrap();
    assert_eq!(
        (
            probe.codec.as_str(),
            probe.width,
            probe.height,
            probe.video_stream_count
        ),
        ("h264", 1920, 1080, 1)
    );
}

fn video_probe_config(dir: &Path, video: &str) -> FfmpegConfig {
    let ffprobe = stub_bin(
        dir,
        "ffprobe",
        &format!(
            "#!/bin/sh\ncat <<'JSON'\n{{\"streams\":[{{\"codec_type\":\"video\",\
             \"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,{video}}}],\
             \"format\":{{\"format_name\":\"matroska,webm\"}}}}\nJSON\n"
        ),
    );
    FfmpegConfig::new(
        dir.join("ffmpeg"),
        ffprobe,
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
}

/// A probe of the header alone can only have met a damaged packet (#1358).
#[tokio::test]
async fn the_opus_message_of_ffprobe_8_0_is_an_error_unless_all_packets_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        "#!/bin/sh\ncase \"$*\" in\n\
         *json*) echo '{}'; echo '[opus @ 0x55] Error parsing Opus packet header.' >&2;;\n\
         *) echo codec_name=opus; echo format_name=matroska,webm;;\nesac\n",
    );
    let config = FfmpegConfig::new(
        dir.path().join("ffmpeg"),
        ffprobe,
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
    .with_ffprobe_version("ffprobe version 8.0.1".to_owned());
    for (sections, accepted) in [("-show_streams", false), ("-show_packets", true)] {
        let path = dir.path().join("input.mkv");
        let probe = probe_json_with(&config, &path, &[sections], ToolRunPurpose::Probe).await;
        assert_eq!(probe.is_ok(), accepted, "{sections}");
    }
}

#[tokio::test]
async fn input_probe_lists_colour_properties_the_source_does_not_state() {
    for (colour, unstated) in [
        ("", vec!["colorspace", "color_primaries", "color_trc"]),
        (
            ",\"color_space\":\"bt709\",\"color_transfer\":\"unknown\"",
            vec!["color_primaries", "color_trc"],
        ),
        (
            ",\"color_space\":\"bt709\",\"color_primaries\":\"bt709\",\"color_transfer\":\"bt709\"",
            vec![],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = video_probe_config(dir.path(), &format!("\"pix_fmt\":\"yuv420p\"{colour}"));
        let probe = probe_input(&config, &dir.path().join("input.mkv"))
            .await
            .unwrap();
        assert_eq!(probe.unstated_colour, unstated);
    }
}

#[tokio::test]
async fn input_probe_takes_the_field_order_only_from_codecs_that_do_not_mark_frames() {
    for (codec, field_order, expected) in [
        ("hevc", "tb", Some("tff")),
        ("hevc", "tt", Some("tff")),
        ("av1", "bt", Some("bff")),
        ("vp9", "bb", Some("bff")),
        ("hevc", "progressive", None),
        ("mpeg2video", "tb", None),
        ("h264", "tt", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        // A later key replaces the codec name of the shared stub.
        let config = video_probe_config(
            dir.path(),
            &format!("\"codec_name\":\"{codec}\",\"field_order\":\"{field_order}\""),
        );
        let probe = probe_input(&config, &dir.path().join("input.mkv"))
            .await
            .unwrap();
        assert_eq!(probe.codec, codec);
        assert_eq!(
            probe.unmarked_field_order, expected,
            "{codec} {field_order}"
        );
    }
}

#[tokio::test]
async fn input_probe_reads_the_average_frame_rate_and_the_time_unit() {
    for (rate, expected) in [
        ("24000/1001", Some((24_000, 1001))),
        ("0/0", None),
        ("25", None),
        ("25/0", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let fields = format!("\"avg_frame_rate\":\"{rate}\",\"time_base\":\"{rate}\"");
        let config = video_probe_config(dir.path(), &fields);
        let probe = probe_input(&config, &dir.path().join("input.mkv"))
            .await
            .unwrap();
        assert_eq!(probe.frame_rate, expected, "{rate}");
        assert_eq!(probe.time_base, expected, "{rate}");
    }
}

/// The numbers in `av_guess_frame_rate` of `FFmpeg`.
#[test]
fn the_encoder_gets_the_exact_frame_rate_unless_it_is_far_above_the_average() {
    for (average, exact, expected) in [
        ("24000/1001", "24000/1001", Some((24_000, 1001))),
        ("31/1", "150/1", Some((150, 1))),
        ("31/1", "210/1", Some((210, 1))),
        ("31/1", "1000/1", Some((31, 1))),
        ("70/1", "1000/1", Some((1000, 1))),
        ("0/0", "150/1", Some((150, 1))),
        ("31/1", "0/0", Some((31, 1))),
        ("0/0", "0/0", None),
    ] {
        let stream = serde_json::json!({"avg_frame_rate": average, "r_frame_rate": exact});
        assert_eq!(encoder_frame_rate(&stream), expected, "{average} {exact}");
    }
}

#[tokio::test]
async fn output_with_another_codec_level_or_bit_depth_is_refused() {
    let mut profile = TranscodeVideoProfile::default_hevc();
    profile.codec_level = Some("5.1".to_owned());
    profile.pixel_format = Some("yuv420p10le".to_owned());
    for (video, problem) in [
        ("\"pix_fmt\":\"yuv420p10le\",\"level\":153", None),
        (
            "\"pix_fmt\":\"yuv420p10le\",\"level\":120",
            Some("codec_level 5.1"),
        ),
        ("\"pix_fmt\":\"yuv420p10le\"", Some("level unknown")),
        (
            "\"pix_fmt\":\"yuv420p\",\"level\":153",
            Some("pixel_format"),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = video_probe_config(dir.path(), video);
        let output = dir.path().join("out.mkv");
        let result = probe_output(&config, &output, "mkv", "hevc", &profile).await;
        match problem {
            None => assert!(result.is_ok(), "{result:?}"),
            Some(problem) => {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(problem), "{error}");
            }
        }
    }
}

#[tokio::test]
async fn full_range_output_meets_an_eight_bit_pixel_format() {
    let mut profile = TranscodeVideoProfile::default_hevc();
    profile.pixel_format = Some("yuv420p".to_owned());
    let dir = tempfile::tempdir().unwrap();
    let config = video_probe_config(dir.path(), "\"pix_fmt\":\"yuvj420p\"");
    probe_output(
        &config,
        &dir.path().join("out.mkv"),
        "mkv",
        "hevc",
        &profile,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn deinterlaced_output_that_is_still_marked_interlaced_is_refused() {
    for (field_order, refused) in [
        (",\"field_order\":\"tt\"", true),
        (",\"field_order\":\"bb\"", true),
        (",\"field_order\":\"tb\"", true),
        (",\"field_order\":\"bt\"", true),
        (",\"field_order\":\"progressive\"", false),
        (",\"field_order\":\"unknown\"", false),
        ("", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config =
            video_probe_config(dir.path(), &format!("\"pix_fmt\":\"yuv420p\"{field_order}"));
        let output = dir.path().join("out.mkv");
        let mut profile = TranscodeVideoProfile::default_hevc();
        probe_output(&config, &output, "mkv", "hevc", &profile)
            .await
            .unwrap();

        profile.deinterlace = voom_core::DeinterlaceMode::Auto;
        let result = probe_output(&config, &output, "mkv", "hevc", &profile).await;
        assert_eq!(result.is_err(), refused, "{field_order}: {result:?}");
        if let Err(error) = result {
            assert!(error.to_string().contains("interlaced"), "{error}");
        }
    }
}

#[test]
fn packets_are_added_up_for_the_video_and_for_the_rest() {
    assert_eq!(packet_bytes("0,10\n1,3\n\n0,5,\n2,4\n", 0), Some((15, 7)));
    assert_eq!(packet_bytes("0,10\n1,3\n", 1), Some((3, 10)));
    assert_eq!(packet_bytes("0,N/A\n", 0), None);
}
