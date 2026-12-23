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
