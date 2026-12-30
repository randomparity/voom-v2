//! Every operation gives `FFmpeg` more time for long media (#1314).

#![expect(
    clippy::unwrap_used,
    reason = "integration tests use unwrap for assertion plumbing"
)]
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use voom_ffmpeg_worker::handler::{
    TranscodeVideoError, handle_check_finished_file, handle_extract_audio, handle_transcode_audio,
};
use voom_ffmpeg_worker::{
    FfmpegConfig, handle_transcode_video, observe_file_facts, preflight_from_process_env,
};
use voom_worker_protocol::{
    CheckFinishedFileRequest, ExtractAudioRequest, TranscodeAudioRequest, TranscodeVideoProfile,
    TranscodeVideoRequest,
};

/// Every run of the tool takes longer than this.
const LIMIT: Duration = Duration::from_secs(4);

struct Media {
    dir: tempfile::TempDir,
    config: FfmpegConfig,
}

impl Media {
    /// Pictures of ten seconds each with a little surround sound. The time for the tools grows with
    /// the stated length, and their work only with the number of pictures.
    fn new(pictures: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tools = preflight_from_process_env().unwrap();
        let seconds = pictures * 10;
        let video = format!("testsrc2=size=64x64:rate=1/10:duration={seconds}");
        let sound = "anullsrc=channel_layout=5.1:sample_rate=48000:duration=2";
        let made = Command::new(&tools.ffmpeg_path)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", &video])
            .args(["-f", "lavfi", "-i", sound, "-c:v", "libx265"])
            .args(["-x265-params", "log-level=error", "-c:a", "flac"])
            .arg(dir.path().join("source.mkv"))
            .status()
            .unwrap();
        assert!(made.success());
        let slow = dir.path().join("ffmpeg");
        let script = format!(
            "#!/bin/sh\nsleep 5\nexec '{}' \"$@\"\n",
            tools.ffmpeg_path.display()
        );
        voom_test_support::executable::write_executable(&slow, script).unwrap();
        let config = FfmpegConfig::new(slow, tools.ffprobe_path, tools.ffmpeg_version, LIMIT);
        Self { dir, config }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A request for the source with its facts, and an output of this name.
    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        output: &str,
        mut request: serde_json::Value,
    ) -> T {
        request["input"] = serde_json::json!({
            "path": self.path("source.mkv"),
            "expected": expected(&self.path("source.mkv")).await,
        });
        request["output"]["staging_root"] = serde_json::json!(self.dir.path());
        request["output"]["path"] = serde_json::json!(self.path(output));
        request["output"]["overwrite"] = false.into();
        serde_json::from_value(request).unwrap()
    }

    async fn convert_video(&self) -> Result<(), TranscodeVideoError> {
        let request: TranscodeVideoRequest = self
            .request(
                "video.mkv",
                serde_json::json!({
                    "output": {"container": "mkv", "video_codec": "hevc"},
                    "profile": TranscodeVideoProfile::default_hevc(),
                }),
            )
            .await;
        handle_transcode_video(&request, &self.config).await?;
        Ok(())
    }

    async fn convert_audio(
        &self,
        output: &str,
        channels: Option<u32>,
    ) -> Result<(), TranscodeVideoError> {
        let id = if channels.is_some() { "added" } else { "sound" };
        let request: TranscodeAudioRequest = self
            .request(
                output,
                serde_json::json!({
                    "output": {"container": "mkv"},
                    "selection": {"selected_streams": [
                        {"snapshot_stream_id": id, "provider_stream_index": 1},
                    ]},
                    "audio": {
                        "target_codec": "eac3",
                        "profile": "default",
                        "add_track": channels.is_some(),
                        "target_channels": channels,
                    },
                }),
            )
            .await;
        handle_transcode_audio(&request, &self.config).await?;
        Ok(())
    }

    async fn extract_audio(&self) -> Result<(), TranscodeVideoError> {
        let request: ExtractAudioRequest = self
            .request(
                "sound.ogg",
                serde_json::json!({
                    "output": {"container": "ogg", "audio_codec": "opus"},
                    "selection": {"snapshot_stream_id": "sound", "provider_stream_index": 1},
                }),
            )
            .await;
        handle_extract_audio(&request, &self.config).await?;
        Ok(())
    }

    /// The source is compared with itself.
    async fn check(&self) -> Result<(), TranscodeVideoError> {
        let source = self.path("source.mkv");
        let request: CheckFinishedFileRequest = serde_json::from_value(serde_json::json!({
            "finished_path": source,
            "original_path": source,
            "original_expected": expected(&source).await,
            "film_rebuilt": false,
        }))
        .unwrap();
        let result = handle_check_finished_file(&request, &self.config).await?;
        assert_eq!(result.problems, Vec::<String>::new());
        Ok(())
    }
}

async fn expected(path: &Path) -> serde_json::Value {
    let facts = observe_file_facts(path).await.unwrap();
    serde_json::json!({
        "size_bytes": facts.size_bytes,
        "content_hash": facts.content_hash,
        "modified_at": null,
        "local_file_key": null,
    })
}

#[tokio::test]
async fn long_media_gets_more_time_in_every_operation() {
    let media = Media::new(25 * 60); // More than four hours: 50 times the limit.
    let (video, converted, added, extracted, checked) = tokio::join!(
        media.convert_video(),
        media.convert_audio("converted.mkv", None),
        media.convert_audio("added.mkv", Some(2)),
        media.extract_audio(),
        media.check(),
    );
    assert_eq!(
        [video, converted, added, extracted, checked],
        [const { Ok(()) }; 5]
    );
}

#[tokio::test]
async fn short_media_keeps_the_limit() {
    let error = Media::new(2).convert_video().await.unwrap_err();

    assert!(error.to_string().contains("ffmpeg timed out"), "{error}");
}
