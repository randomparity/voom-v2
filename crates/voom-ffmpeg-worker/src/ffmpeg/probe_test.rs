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
