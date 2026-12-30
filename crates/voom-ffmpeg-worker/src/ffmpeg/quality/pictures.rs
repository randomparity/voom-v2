//! Pictures of a weak scene, for a quality report (ADR 0189).

use std::fmt::Write as _;
use std::path::Path;

use tokio::process::Command;
use voom_worker_protocol::{
    JpegPicture, MOST_PICTURE_BYTES, TakePicturesRequest, TakePicturesResult, ToolRunPurpose,
};

use super::super::film;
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
/// Reading begins this long before the wanted picture: more than the usual distance of key frames,
/// since a transport stream is only shown from the next one on.
const READ_BEFORE_US: i64 = 15_000_000;
/// With a larger difference in length the time in the original jumps. `FFmpeg` removes jumps of 10
/// seconds and more. Tracks other than the video make a smaller difference.
const MOST_LENGTH_DIFFERENCE_MS: u64 = 5000;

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
    let folder = tempfile::tempdir().map_err(file_error)?;
    let paths = [("new", new_path.as_path()), ("old", old_path.as_path())];
    let offset = offset_us(request.at_ms, new.frame_rate.or(old.frame_rate));
    let jumps = time_jumps(new.duration_ms, old.duration_ms);
    let first = first_pictures(config, folder.path(), &paths, jumps).await?;
    let film_start = film::frame_at(first[1]);
    let old_filters = original_filters(
        config,
        &old,
        &new,
        &request.changes,
        film::Start::InStepWith(film_start),
    )?;
    let mut wanted = first.map(|time| time + offset);
    if request.changes.deinterlace.is_film() {
        wanted[1] = film::time_of(film_start) + offset;
    }
    let old_filters = format!("{old_filters},");
    let filters = ["", old_filters.as_str()];
    // A seek in a transport stream can end up behind the picture. Reading all of the file takes long,
    // but finds it. With jumps no seek is possible.
    for seeks in [true, false].into_iter().filter(|seeks| !(*seeks && jumps)) {
        let mut command = ffmpeg_in(config, folder.path(), jumps);
        let mut graph = Vec::new();
        for (index, (file, path)) in paths.iter().enumerate() {
            let start =
                Some(wanted[index] - READ_BEFORE_US).filter(|start| seeks && *start > first[index]);
            if let Some(start) = start {
                command.args(["-seek_timestamp", "1", "-ss", &seconds(start)]);
            }
            command.arg("-i").arg(path);
            graph.push(chains(
                &format!("[{index}:V:0]{}", filters[index]),
                &seconds(wanted[index]),
                start.is_some(),
                file,
            ));
        }
        command.args(["-filter_complex", &graph.join(";")]);
        for (attempt, (_, quality)) in ATTEMPTS.iter().enumerate() {
            for (file, _) in paths {
                command
                    .args(["-map", &format!("[{file}{attempt}]")])
                    .args(["-frames:v", "1", "-fps_mode", "passthrough"])
                    .args(["-q:v", &quality.to_string(), "-f", "mjpeg"])
                    .arg(jpeg_name(file, attempt));
            }
        }
        run_ffmpeg_command(config, command, ToolRunPurpose::Pictures).await?;
        let found = |file| {
            let picture = std::fs::metadata(folder.path().join(jpeg_name(file, 0)));
            picture.is_ok_and(|picture| picture.len() > 0)
        };
        if found("new") && found("old") {
            break;
        }
    }
    best_pair(folder.path(), request.at_ms).await
}

/// Whether the time in the original jumps, as in a recording that was joined from two. The converted
/// file has no jumps.
fn time_jumps(new_ms: Option<u64>, old_ms: Option<u64>) -> bool {
    let difference = new_ms.zip(old_ms).map(|(new, old)| new.abs_diff(old));
    difference.is_some_and(|difference| difference > MOST_LENGTH_DIFFERENCE_MS)
}

/// Its times are those in the files, which do not have to begin at 0, or `without_jumps`, as in a
/// conversion.
fn ffmpeg_in(config: &FfmpegConfig, folder: &Path, without_jumps: bool) -> Command {
    let mut command = Command::new(&config.ffmpeg_path);
    command.current_dir(folder).kill_on_drop(true).args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-v",
        "warning",
        "-y",
    ]);
    if !without_jumps {
        command.arg("-copyts");
    }
    command
}

/// The time of the first picture of each file, in microseconds. The scorers count from there. It can
/// be later than what the file says: a recording can begin in the middle of a group of pictures.
async fn first_pictures(
    config: &FfmpegConfig,
    folder: &Path,
    paths: &[(&str, &Path); 2],
    without_jumps: bool,
) -> Result<[i64; 2], FfmpegError> {
    let mut command = ffmpeg_in(config, folder, without_jumps);
    for (_, path) in paths {
        command.arg("-i").arg(path);
    }
    for (index, (file, _)) in paths.iter().enumerate() {
        // `metadata` only prints pictures that have some, and `signalstats` gives it some.
        let filters = format!("settb=1/1000000,signalstats,metadata=print:file={file}.txt");
        command
            .args(["-map", &format!("{index}:V:0"), "-vf", &filters])
            .args(["-frames:v", "1", "-fps_mode", "passthrough"])
            .args(["-f", "null", "-"]);
    }
    run_ffmpeg_command(config, command, ToolRunPurpose::Pictures).await?;
    let mut times = [0; 2];
    for (time, (file, path)) in times.iter_mut().zip(paths) {
        let text = tokio::fs::read_to_string(folder.join(format!("{file}.txt"))).await;
        *time = first_time(&text.unwrap_or_default()).ok_or_else(|| {
            FfmpegError::FfmpegFailed(format!("no picture of {} can be read", path.display()))
        })?;
    }
    Ok(times)
}

/// Out of `frame:0    pts:21      pts_time:0.021`. That last number has only six digits.
fn first_time(printed: &str) -> Option<i64> {
    let words = printed.lines().next()?.split_whitespace();
    let mut times = words.filter_map(|word| word.strip_prefix("pts:"));
    times.next()?.parse().ok()
}

/// How long after the first picture of a video to look for the wanted one, in microseconds. That is
/// between two pictures, because files round their times differently.
fn offset_us(at_ms: u64, frame_rate: Option<(u64, u64)>) -> i64 {
    let known = frame_rate.filter(|(frames, seconds)| *frames > 0 && *seconds > 0);
    let (frames, seconds) = known.unwrap_or((25, 1));
    let [at_ms, frames, seconds] = [at_ms, frames, seconds].map(i128::from);
    let wanted = at_ms * frames / (seconds * 1000);
    let micros = (2 * wanted - 1) * seconds * 1_000_000 / (2 * frames);
    // Far behind the end of each video, and small enough to add another time.
    i64::try_from(micros).unwrap_or(i64::MAX).min(i64::MAX / 4)
}

fn seconds(micros: i64) -> String {
    let sign = if micros < 0 { "-" } else { "" };
    let micros = micros.unsigned_abs();
    format!("{sign}{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

/// The filters that make one output for each attempt, with square pixels, out of the first picture
/// from `wanted` on. After a seek there must be an earlier one, or the wanted one can be missing.
fn chains(input: &str, wanted: &str, after_seek: bool, file: &str) -> String {
    let count = ATTEMPTS.len();
    let complete = if after_seek {
        format!("*lte(start_t\\,{wanted})")
    } else {
        String::new()
    };
    let mut graph = format!(
        "{input}select=gte(t\\,{wanted}){complete},\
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
