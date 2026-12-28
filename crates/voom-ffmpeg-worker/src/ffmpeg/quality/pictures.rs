//! Pictures of a weak scene, for a quality report (ADR 0189).

use std::fmt::Write as _;
use std::path::Path;

use tokio::process::Command;
use voom_worker_protocol::{
    JpegPicture, MOST_PICTURE_BYTES, TakePicturesRequest, TakePicturesResult, ToolRunPurpose,
};

use super::super::probe::probe_input;
use super::super::process::run_ffmpeg_command;
use super::super::{FfmpegConfig, FfmpegError};
use super::file_error;
use super::scorers::original_filters;

/// The longest side of a picture, and how much it is compressed: the best first. Both pictures use
/// the first one with which both are small enough, or their difference would come from here.
const ATTEMPTS: [(u32, u32); 7] = [
    (LARGEST, 3),
    (LARGEST, 5),
    (LARGEST, 8),
    (LARGEST, 13),
    (LARGEST, 22),
    (640, 22),
    (320, 22),
];
const LARGEST: u32 = 960;

/// Takes the picture at the same time out of both files.
///
/// # Errors
/// Returns an error when the files cannot be compared picture by picture, and when one of them has
/// no picture at this time.
pub(crate) async fn take_pictures(
    config: &FfmpegConfig,
    request: &TakePicturesRequest,
) -> Result<TakePicturesResult, FfmpegError> {
    let absolute = |path: &str| std::path::absolute(path).map_err(file_error);
    let new_path = absolute(&request.converted_path)?;
    let old_path = absolute(&request.original_path)?;
    let (new, old) = tokio::try_join!(
        probe_input(config, &new_path),
        probe_input(config, &old_path)
    )?;
    let old_filters = original_filters(config, &old, &new, &request.changes)?;
    let start = seek_before(request.at_ms, new.frame_rate.or(old.frame_rate));
    let folder = tempfile::tempdir().map_err(file_error)?;
    let mut command = Command::new(&config.ffmpeg_path);
    command.current_dir(folder.path()).args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-v",
        "warning",
    ]);
    for path in [&new_path, &old_path] {
        command.args(["-ss", &start]).arg("-i").arg(path);
    }
    let graph = [
        chains("[0:v:0]", "new"),
        chains(&format!("[1:V:0]{old_filters},"), "old"),
    ];
    command.args(["-filter_complex", &graph.join(";")]);
    for (attempt, (_, quality)) in ATTEMPTS.iter().enumerate() {
        for file in ["new", "old"] {
            command
                .args(["-map", &format!("[{file}{attempt}]")])
                .args(["-frames:v", "1", "-fps_mode", "passthrough"])
                .args(["-q:v", &quality.to_string(), "-f", "mjpeg"])
                .arg(jpeg_name(file, attempt));
        }
    }
    command.kill_on_drop(true);
    run_ffmpeg_command(config, command, ToolRunPurpose::Pictures).await?;
    best_pair(folder.path(), request.at_ms).await
}

/// Where to start reading, in seconds, so that the second picture is the wanted one. That is between
/// two pictures: files round their times differently. The first picture is skipped because a
/// deinterlacer has nothing before it to compare with.
fn seek_before(at_ms: u64, frame_rate: Option<(u64, u64)>) -> String {
    let known = frame_rate.filter(|(frames, seconds)| *frames > 0 && *seconds > 0);
    let (frames, seconds) = known.unwrap_or((25, 1));
    let [at_ms, frames, seconds] = [at_ms, frames, seconds].map(u128::from);
    let wanted = (at_ms * frames / (seconds * 1000)).max(2);
    let micros = (2 * wanted - 3) * seconds * 1_000_000 / (2 * frames);
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

/// The filters that make one output for each attempt, with square pixels.
fn chains(input: &str, file: &str) -> String {
    let count = ATTEMPTS.len();
    let mut graph = format!(
        "{input}select=eq(n\\,1),\
         scale=w='trunc(min(min(iw*sar,{LARGEST}),{LARGEST}*dar)/2)*2':h='trunc(ow/dar/2)*2':\
         out_range=full:out_color_matrix=bt601,format=yuvj420p,setsar=1,split={count}"
    );
    for attempt in 0..count {
        let _ = write!(graph, "[{file}{attempt}s]");
    }
    for (attempt, (side, _)) in ATTEMPTS.iter().enumerate() {
        let _ = write!(
            graph,
            ";[{file}{attempt}s]scale=w='trunc(iw*{side}/{LARGEST}/2)*2':h=-2[{file}{attempt}]"
        );
    }
    graph
}

fn jpeg_name(file: &str, attempt: usize) -> String {
    format!("{file}{attempt}.jpg")
}

async fn best_pair(folder: &Path, at_ms: u64) -> Result<TakePicturesResult, FfmpegError> {
    let nothing = |file: &str| {
        FfmpegError::FfmpegFailed(format!("the {file} file has no picture at {at_ms} ms"))
    };
    for attempt in 0..ATTEMPTS.len() {
        let read = |file| tokio::fs::read(folder.join(jpeg_name(file, attempt)));
        let new = read("new").await.unwrap_or_default();
        let old = read("old").await.unwrap_or_default();
        if new.is_empty() {
            return Err(nothing("converted"));
        }
        if old.is_empty() {
            return Err(nothing("original"));
        }
        if new.len().max(old.len()) <= MOST_PICTURE_BYTES {
            let picture = |file: &[u8]| JpegPicture::new(file).map_err(FfmpegError::FfmpegFailed);
            return Ok(TakePicturesResult {
                original: picture(&old)?,
                converted: picture(&new)?,
            });
        }
    }
    Err(FfmpegError::FfmpegFailed(format!(
        "the pictures at {at_ms} ms cannot be made small enough"
    )))
}

#[cfg(test)]
#[path = "pictures_test.rs"]
mod tests;
