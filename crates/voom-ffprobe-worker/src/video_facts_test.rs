#![expect(
    clippy::unwrap_used,
    reason = "tests use direct assertions and bounded fixture setup"
)]
use std::path::PathBuf;

use serde_json::json;

use super::*;
use crate::ffprobe::FFPROBE_BIN_ENV;

fn stream(value: &Value) -> &Map<String, Value> {
    value.as_object().unwrap()
}

fn fake_ffprobe(dir: &Path, json: &Value, packets: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("ffprobe");
    let script = format!(
        "#!/bin/sh\nif [ \"${{1:-}}\" = -version ]; then echo 'ffprobe version 8.1 Copyright'; exit 0; fi\ncase \"$*\" in\n*packet=size*)\n{packets}\n;;\n*) cat <<'JSON'\n{json}\nJSON\n;;\nesac\n"
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn probed_bitrate(json: &Value, packets: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let ffprobe = fake_ffprobe(dir.path(), json, packets);
    let config = FfprobeConfig::from_env_pairs([(FFPROBE_BIN_ENV, ffprobe.as_os_str())]).unwrap();
    let media = dir.path().join("clip.mkv");
    std::fs::write(&media, b"media").unwrap();
    let snapshot = probe_snapshot(&media, &config, "2026-12-23T00:00:00Z")
        .await
        .unwrap();
    snapshot["streams"][0]["bit_rate"].clone()
}

#[test]
fn hdr_format_follows_the_transfer_and_dolby_vision_data() {
    for (value, expected) in [
        (json!({}), "none"),
        (json!({"color_transfer": "bt709"}), "none"),
        (json!({"color_transfer": "smpte2084"}), "hdr10"),
        (json!({"color_transfer": "arib-std-b67"}), "hlg"),
        (json!({"codec_tag_string": "dvh1"}), "dolby_vision"),
        (
            json!({"color_transfer": "smpte2084", "side_data_list": [
                {"side_data_type": "DOVI configuration record"}
            ]}),
            "dolby_vision",
        ),
    ] {
        assert_eq!(hdr_format(stream(&value)), expected, "{value}");
    }
}

#[test]
fn only_interlaced_field_orders_count_as_interlaced() {
    for order in ["tt", "bb", "tb", "bt"] {
        assert!(
            is_interlaced(stream(&json!({"field_order": order}))),
            "{order}"
        );
    }
    for value in [
        json!({}),
        json!({"field_order": "progressive"}),
        json!({"field_order": "unknown"}),
    ] {
        assert!(!is_interlaced(stream(&value)), "{value}");
    }
}

fn tagged_file(video: &str, audio: &Value) -> Value {
    json!({
        "format": {"bit_rate": "5000000", "duration": "10.0"},
        "streams": [
            {"codec_type": "video", "tags": {"BPS-eng": video}},
            audio,
            {"codec_type": "attachment"}
        ]
    })
}

#[test]
fn statistics_tags_count_only_when_they_fit_the_file() {
    let audio = json!({"codec_type": "audio", "bit_rate": "640000"});
    for (file, fits) in [
        (tagged_file("4000000", &audio), true),
        (tagged_file("4360000", &audio), true),
        (tagged_file("4360001", &audio), false),
        (
            tagged_file("4000000", &json!({"codec_type": "audio"})),
            false,
        ),
    ] {
        assert_eq!(statistics_tags_fit(stream(&file)), fits, "{file}");
    }
    let mut unsized_file = tagged_file("4000000", &audio);
    unsized_file["format"]
        .as_object_mut()
        .unwrap()
        .remove("bit_rate");
    assert!(!statistics_tags_fit(stream(&unsized_file)));
}

#[test]
fn packet_sizes_give_bits_per_second() {
    assert_eq!(bitrate_from_packet_sizes("1000\n250,\n", 2.0), Some(5000));
    assert_eq!(bitrate_from_packet_sizes("N/A\n", 2.0), None);
    assert_eq!(bitrate_from_packet_sizes("1000\n", 0.000_000_1), None);
    assert_eq!(
        bitrate_from_packet_sizes(&format!("{}\n1\n", u64::MAX), 2.0),
        None
    );
}

#[tokio::test]
async fn a_stale_statistics_tag_is_replaced_by_a_measured_bitrate() {
    let file = tagged_file(
        "40000000",
        &json!({"codec_type": "audio", "bit_rate": "640000"}),
    );

    assert_eq!(
        probed_bitrate(&file, "printf '3000000\\n2000000,\\n'").await,
        4_000_000
    );
}

#[tokio::test]
async fn a_stated_bitrate_is_not_measured() {
    let file = tagged_file(
        "4000000",
        &json!({"codec_type": "audio", "bit_rate": "640000"}),
    );

    assert_eq!(probed_bitrate(&file, "echo 999").await, 4_000_000);
}

#[tokio::test]
async fn a_failed_measurement_leaves_the_bitrate_unknown() {
    let file = tagged_file("4000000", &json!({"codec_type": "audio"}));

    assert_eq!(probed_bitrate(&file, "exit 1").await, Value::Null);
}
