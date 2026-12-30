//! Takes pictures out of real files with the installed `FFmpeg` (ADR 0189).

#![expect(
    clippy::unwrap_used,
    reason = "integration tests use unwrap for assertion plumbing"
)]

use std::path::PathBuf;
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use voom_core::DeinterlaceMode;
use voom_ffmpeg_worker::handler::{TranscodeVideoError, handle_take_pictures};
use voom_ffmpeg_worker::{DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, preflight_from_process_env};
use voom_worker_protocol::{
    JpegPicture, MOST_PICTURE_BYTES, PictureChanges, PictureSize, TakePicturesRequest,
    TakePicturesResult,
};

const PLAIN: PictureChanges = PictureChanges {
    deinterlace: DeinterlaceMode::Off,
    new_size: None,
};
/// Picture `n` has the brightness `16 + n * 9 % 200`.
const COUNTED: &str = "color=gray:size=320x180:rate=24000/1001:duration=4,format=yuv420p,\
     geq=lum='16+mod(N*9\\,200)':cb=128:cr=128";

struct Bench {
    folder: tempfile::TempDir,
    config: FfmpegConfig,
}

fn bench() -> Bench {
    let preflight = preflight_from_process_env().unwrap();
    let config = FfmpegConfig::new(
        preflight.ffmpeg_path,
        preflight.ffprobe_path,
        preflight.ffmpeg_version,
        DEFAULT_PROCESS_TIMEOUT,
    );
    Bench {
        folder: tempfile::tempdir().unwrap(),
        config: config.with_deinterlace_filter(preflight.deinterlace_filter),
    }
}

impl Bench {
    fn ffmpeg(&self, args: &[&str]) {
        let status = Command::new(&self.config.ffmpeg_path)
            .current_dir(self.folder.path())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn encode(&self, input: &[&str], filter: &str, output: &str) {
        let mut args = input.to_vec();
        args.extend(["-vf", filter, "-c:v", "libx265", "-preset", "ultrafast"]);
        args.extend(["-x265-params", "crf=4:log-level=error", output]);
        self.ffmpeg(&args);
    }

    async fn take(
        &self,
        at_ms: u64,
        changes: PictureChanges,
    ) -> Result<TakePicturesResult, TranscodeVideoError> {
        let text = |name| self.folder.path().join(name).to_string_lossy().into_owned();
        let request = TakePicturesRequest {
            converted_path: text("new.mkv"),
            original_path: text("old.mkv"),
            changes,
            at_ms,
        };
        handle_take_pictures(&request, &self.config).await
    }

    fn file(&self, picture: &JpegPicture) -> PathBuf {
        let path = self.folder.path().join("picture.jpg");
        std::fs::write(&path, STANDARD.decode(picture.base64()).unwrap()).unwrap();
        path
    }

    fn size(&self, picture: &JpegPicture) -> String {
        let output = Command::new(&self.config.ffprobe_path)
            .args(["-v", "error", "-of", "csv=p=0:s=x"])
            .args(["-show_entries", "stream=width,height"])
            .arg(self.file(picture))
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// The average brightness, as the video states it. A JPEG uses all 256 values.
    fn brightness(&self, picture: &JpegPicture) -> f64 {
        let output = Command::new(&self.config.ffmpeg_path)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(self.file(picture))
            .args(["-vf", "extractplanes=y"])
            .args(["-f", "rawvideo", "-"])
            .output()
            .unwrap();
        let sum: u32 = output.stdout.iter().copied().map(u32::from).sum();
        let average = f64::from(sum) / f64::from(u32::try_from(output.stdout.len()).unwrap());
        16.0 + average * 219.0 / 255.0
    }
}

#[tokio::test]
async fn both_pictures_are_the_wanted_one() {
    let bench = bench();
    bench.encode(&["-f", "lavfi", "-i", COUNTED], "null", "old.mkv");
    // Its times are rounded in another way, and it has other key frames.
    bench.encode(&["-i", "old.mkv"], "null", "new.mp4");
    std::fs::rename(
        bench.folder.path().join("new.mp4"),
        bench.folder.path().join("new.mkv"),
    )
    .unwrap();
    for number in [2, 3, 47, 60, 95] {
        // A little after its start.
        let at_ms = number * 1001 / 24 + 5;
        let pictures = bench.take(at_ms, PLAIN).await.unwrap();
        let expected = f64::from(16 + u32::try_from(number * 9 % 200).unwrap());
        for picture in [&pictures.original, &pictures.converted] {
            let found = bench.brightness(picture);
            assert!(
                (found - expected).abs() < 3.0,
                "{number}: {found} {expected}"
            );
        }
    }
}

/// A seek in a transport or program stream ends at another place than in the converted file.
#[tokio::test]
async fn recordings_give_the_same_picture_as_their_converted_file() {
    // Without noise a program stream has several pictures in a packet, and times only for some.
    let source = "color=gray:size=320x180:rate=25:duration=32,format=yuv420p,\
         geq=lum='20+mod(N*9\\,200)':cb=128:cr=128,noise=alls=8:allf=t";
    let h264 = "libx264 -preset ultrafast -crf 6 -sc_threshold 0";
    let mpeg2 = "mpeg2video -q:v 2 -bf 2 -sc_threshold 1000000000";
    // The video begins after the audio.
    for (file, codec, key_frame_every, first_picture) in [
        ("old.ts", h264, "250", 0),
        ("old.m2ts", h264, "25", 0),
        ("old.mpg", mpeg2, "15", 0),
        // Reading must begin before the usual distance.
        ("old.ts", h264, "500", 0),
        // It begins with pictures that cannot be shown, since they need earlier ones.
        ("old.ts", mpeg2, "75", 150),
    ] {
        let bench = bench();
        let mut args = vec!["-f", "lavfi", "-i", "sine=duration=32", "-itsoffset", "0.5"];
        args.extend(["-f", "lavfi", "-i", source, "-map", "1:v", "-map", "0:a"]);
        args.push("-c:v");
        args.extend(codec.split(' '));
        args.extend(["-g", key_frame_every, "-keyint_min", key_frame_every]);
        args.extend(["-fps_mode", "passthrough", "-c:a", "mp2", file]);
        bench.ffmpeg(&args);
        let path = |name| bench.folder.path().join(name);
        if first_picture > 0 {
            bench.ffmpeg(&["-ss", "4", "-i", file, "-map", "0", "-c", "copy", "cut.ts"]);
            std::fs::rename(path("cut.ts"), path(file)).unwrap();
        }
        std::fs::rename(path(file), path("old.mkv")).unwrap();
        bench.encode(&["-i", "old.mkv", "-map", "0"], "null", "new.mkv");
        for at_ms in [10, 6010, 19_010, 23_010] {
            let pictures = bench.take(at_ms, PLAIN).await.unwrap();
            let number = first_picture + at_ms / 40;
            let expected = f64::from(20 + u32::try_from(number * 9 % 200).unwrap());
            for picture in [&pictures.original, &pictures.converted] {
                let found = bench.brightness(picture);
                assert!(
                    (found - expected).abs() < 3.0,
                    "{file} {key_frame_every} {at_ms}: {found} {expected}"
                );
            }
        }
    }
}

/// The time in a recording that was joined from two jumps. In its converted file it does not.
#[tokio::test]
async fn a_joined_recording_gives_the_same_picture_as_its_converted_file() {
    // Forwards; and back to a time that the first part had already.
    for second_part_begins in ["1000", "0"] {
        let bench = bench();
        let path = |name| bench.folder.path().join(name);
        let mut joined = Vec::new();
        for (part, seconds, begins) in [(0, 12, "0"), (1, 24, second_part_begins)] {
            let source = format!(
                "color=gray:size=320x180:rate=25:duration={seconds},format=yuv420p,\
                 geq=lum='20+{part}*100+mod(N*9\\,90)':cb=128:cr=128"
            );
            let mut args = vec!["-f", "lavfi", "-i", &source, "-c:v", "libx264"];
            args.extend(["-preset", "ultrafast", "-crf", "6"]);
            args.extend(["-output_ts_offset", begins, "part.ts"]);
            bench.ffmpeg(&args);
            joined.extend(std::fs::read(path("part.ts")).unwrap());
        }
        std::fs::write(path("old.mkv"), joined).unwrap();
        bench.encode(&["-i", "old.mkv"], "null", "new.mkv");
        for at_ms in [2010, 14_010, 20_010, 34_010] {
            let pictures = bench.take(at_ms, PLAIN).await.unwrap();
            let number = u32::try_from(at_ms / 40).unwrap();
            let expected = match number.checked_sub(300) {
                Some(in_second) => 120 + in_second * 9 % 90,
                None => 20 + number * 9 % 90,
            };
            for picture in [&pictures.original, &pictures.converted] {
                let found = bench.brightness(picture);
                assert!(
                    (found - f64::from(expected)).abs() < 3.0,
                    "{second_part_begins} {at_ms}: {found} {expected}"
                );
            }
        }
    }
}

#[tokio::test]
async fn the_original_gets_the_changes_that_were_made_on_purpose() {
    let bench = bench();
    // Wide pixels, as on a DVD.
    let source = "testsrc2=size=720x480:rate=25:duration=2,setsar=32/27";
    bench.encode(&["-f", "lavfi", "-i", source], "null", "old.mkv");
    bench.encode(&["-i", "old.mkv"], "scale=360:240", "new.mkv");
    let changes = PictureChanges {
        deinterlace: if bench.config.has_deinterlace_filter() {
            DeinterlaceMode::Auto
        } else {
            DeinterlaceMode::Off
        },
        new_size: Some(PictureSize {
            width: 360,
            height: 240,
        }),
    };
    let pictures = bench.take(1000, changes).await.unwrap();
    assert_eq!(bench.size(&pictures.original), "426x238");
    assert_eq!(bench.size(&pictures.converted), "426x238");

    let error = bench.take(1000, PLAIN).await.unwrap_err();
    assert!(error.to_string().contains("360x240"), "{error}");
}

#[tokio::test]
async fn pictures_with_much_detail_still_fit() {
    let bench = bench();
    let noise = "color=gray:size=1920x1080:rate=25:duration=0.4,noise=alls=100:allf=t";
    bench.encode(&["-f", "lavfi", "-i", noise], "null", "old.mkv");
    // The converted one is smooth, and is compressed as much as the other one.
    bench.encode(&["-i", "old.mkv"], "gblur=sigma=40", "new.mkv");
    let pictures = bench.take(200, PLAIN).await.unwrap();
    let bytes = |picture: &JpegPicture| STANDARD.decode(picture.base64()).unwrap().len();
    assert!(bytes(&pictures.original) <= MOST_PICTURE_BYTES);
    assert_eq!(
        bench.size(&pictures.original),
        bench.size(&pictures.converted)
    );
    assert_eq!(bench.size(&pictures.original), "640x360");
}

#[tokio::test]
async fn a_time_after_the_end_has_no_picture() {
    let bench = bench();
    bench.encode(&["-f", "lavfi", "-i", COUNTED], "null", "old.mkv");
    bench.encode(&["-t", "2", "-i", "old.mkv"], "null", "new.mkv");
    let error = bench.take(3000, PLAIN).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the converted file has no picture at 3000 ms"),
        "{error}"
    );
}
