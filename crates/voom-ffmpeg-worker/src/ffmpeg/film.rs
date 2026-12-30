//! Gives film that was spread over 29.97 frames per second its own pictures back (ADR 0191).
//!
//! Such a transfer makes five frames out of four pictures: it spreads some pictures over the fields of
//! two frames. The filters put the fields together again, and remove the repeated frame.

use std::path::Path;

use tokio::process::Command;
use tokio::task::JoinSet;
use voom_worker_protocol::{FileContent, FilmCheck, MediaTool, StreamKind, ToolRunPurpose};

use super::process::{classify_process_failure, recorded_output};
use super::{FfmpegConfig, FfmpegError, InputProbe, VideoTranscodeInput};

/// Every filter that the work needs and a build of `FFmpeg` can lack.
pub(crate) const FILTERS: [&str; 6] = [
    "bwdif",
    "decimate",
    "fieldmatch",
    "fps",
    "setpts",
    "signalstats",
];

/// The pictures of the film per second.
const FILM_RATE: (u64, u64) = (24_000, 1001);

/// Parts of a video can be stored with 24 frames per second and marks to repeat fields. This spreads
/// all frames evenly, or removing one of five would shorten those parts.
///
/// The first frame gets the place of the picture of the film that is nearest to it, and all others are
/// counted from there. Rounded times are up to a millisecond too early or too late. Without the 8 ms,
/// or with places counted from time 0, some of them would fall into the frame before, and frames
/// would be lost and repeated.
const SPREAD: &str = "setpts='PTS-STARTPTS+(round(round(STARTPTS*TB*24000/1001)*1.25)*1001/30000\
                      +0.008)/TB',fps=30000/1001:round=down";

/// Finds the fields that belong together. Frames that stay combed are marked interlaced.
const MATCH: &str = "fieldmatch=order=auto:combmatch=full";

/// Deinterlaces the frames that stay combed, and removes the frame of five that repeats most.
const FINISH: &str = "bwdif=mode=send_frame:parity=auto:deint=interlaced,decimate";

/// The filters for the pictures of the film.
pub(super) fn filters(source: VideoTranscodeInput<'_>) -> String {
    format!("{SPREAD},{},{FINISH}", field_match(source))
}

/// The same for a video that is read from behind a seek, whose first frame is at `first_us`. The
/// groups of five begin where they do in the whole video, and the pictures get their real times.
pub(super) fn filters_after_seek(source: VideoTranscodeInput<'_>, first_us: i64) -> String {
    format!(
        "settb=1/1000000,setpts=PTS-({first_us})+8000,fps=30000/1001:round=down,\
         select='if(isnan(prev_selected_pts),not(mod(pts,5)),1)',{},{FINISH},\
         settb=1/1000000,setpts=PTS+({first_us})",
        field_match(source)
    )
}

/// The filter takes a frame without a field order for one with the top field first.
fn field_match(source: VideoTranscodeInput<'_>) -> String {
    source.unmarked_field_order.map_or_else(
        || MATCH.to_owned(),
        |order| format!("setfield={order},{MATCH}"),
    )
}

/// How many pictures the filters made, by the messages of `FFmpeg`.
pub(super) fn pictures_made(log: &str) -> Option<usize> {
    let spread = log
        .lines()
        .filter(|line| line.contains(" frames in, "))
        .filter_map(|line| {
            let (before, _) = line.split_once(" frames out;")?;
            before.rsplit(' ').next()?.parse::<usize>().ok()
        })
        .max()?;
    Some(spread - spread / 5)
}

/// The facts of the video as they are after [`filters`].
pub(crate) fn rebuilt(input: &InputProbe) -> InputProbe {
    InputProbe {
        frame_rate: Some(FILM_RATE),
        encoder_frame_rate: Some(FILM_RATE),
        // One tick per picture. The unit of the source can be a frame of 29.97 per second.
        time_base: None,
        ..input.clone()
    }
}

/// The original with as many pictures as the film has in its length.
pub(crate) fn expected_content(original: &FileContent) -> FileContent {
    let mut expected = original.clone();
    let videos = expected.streams.iter_mut();
    for video in videos.filter(|stream| stream.kind == StreamKind::Video) {
        let length = u64::try_from(video.end_ms - video.start_ms).unwrap_or(0);
        video.frames = length.saturating_mul(FILM_RATE.0) / (FILM_RATE.1 * 1000);
    }
    expected
}

const PIECES: u64 = 12;
const PIECE_MS: u64 = 5000;
/// So many pieces are read at the same time.
const PARALLEL_PIECES: usize = 4;

/// Looks at pieces from all of the video for the repeated frame of film.
///
/// # Errors
/// Fails when `FFmpeg` cannot read the video, and when the length of the video is not known.
pub(crate) async fn check(
    config: &FfmpegConfig,
    path: &Path,
    input: &InputProbe,
) -> Result<FilmCheck, FfmpegError> {
    let duration_ms = input.duration_ms.ok_or_else(|| {
        FfmpegError::UnsupportedInput(
            "the source does not state how long it is, so VOOM cannot look for film in it"
                .to_owned(),
        )
    })?;
    config.progress.set("looking for film".to_owned());
    let filters = format!(
        "{SPREAD},{},signalstats,metadata=print:key=lavfi.signalstats.YDIF:file=-",
        field_match(input.into())
    );
    let mut starts = piece_starts(duration_ms).into_iter();
    let mut running = JoinSet::new();
    let mut sum = FilmCheck {
        moving_groups: 0,
        film_groups: 0,
    };
    loop {
        while running.len() < PARALLEL_PIECES
            && let Some(start_ms) = starts.next()
        {
            let command = piece_command(config, path, start_ms, &filters);
            let config = config.clone();
            running.spawn(async move { look_at(&config, command).await });
        }
        let Some(piece) = running.join_next().await else {
            return Ok(sum);
        };
        let piece = piece.map_err(|err| {
            FfmpegError::FfmpegFailed(format!("looking for film stopped: {err}"))
        })??;
        sum.moving_groups += piece.moving_groups;
        sum.film_groups += piece.film_groups;
    }
}

/// `None` stands for the whole video.
fn piece_starts(duration_ms: u64) -> Vec<Option<u64>> {
    if duration_ms < 2 * PIECES * PIECE_MS {
        return vec![None];
    }
    (0..PIECES)
        .map(|index| Some((2 * index + 1) * duration_ms / (2 * PIECES)))
        .collect()
}

fn piece_command(
    config: &FfmpegConfig,
    path: &Path,
    start_ms: Option<u64>,
    filters: &str,
) -> Command {
    let mut command = Command::new(&config.ffmpeg_path);
    command.args(["-hide_banner", "-nostdin", "-nostats", "-v", "error"]);
    if let Some(start_ms) = start_ms {
        command.args(["-ss", &format!("{start_ms}ms")]);
        command.args(["-t", &format!("{PIECE_MS}ms")]);
    }
    command
        .arg("-i")
        .arg(path)
        .args(["-map", "0:V:0", "-vf", filters])
        .args(["-fps_mode", "passthrough", "-f", "null", "-"])
        .kill_on_drop(true);
    command
}

async fn look_at(config: &FfmpegConfig, mut command: Command) -> Result<FilmCheck, FfmpegError> {
    let output = recorded_output(
        config,
        &mut command,
        ToolRunPurpose::FilmCheck,
        MediaTool::Ffmpeg,
        FfmpegError::FfmpegFailed,
    )
    .await?;
    if !output.status.success() {
        return Err(classify_process_failure(
            MediaTool::Ffmpeg,
            &output,
            FfmpegError::FfmpegFailed,
        ));
    }
    Ok(count_groups(&differences(&String::from_utf8_lossy(
        &output.stdout,
    ))))
}

/// How much each frame differs from the one before it. The first one has none before it.
fn differences(printed: &str) -> Vec<f64> {
    printed
        .lines()
        .filter_map(|line| line.strip_prefix("lavfi.signalstats.YDIF="))
        .filter_map(|value| value.trim().parse().ok())
        .skip(1)
        .collect()
}

/// Any five frames in a row of film have one repeat. Without motion all of them look like repeats,
/// and at a cut one differs far more than the others.
fn count_groups(differences: &[f64]) -> FilmCheck {
    const LEAST_MOTION: f64 = 0.8;
    const CUT: f64 = 15.0;
    let mut check = FilmCheck {
        moving_groups: 0,
        film_groups: 0,
    };
    for group in differences.chunks_exact(5) {
        let mut sorted = [0.0; 5];
        sorted.copy_from_slice(group);
        sorted.sort_by(f64::total_cmp);
        let [smallest, second, middle, _, largest] = sorted;
        if middle < LEAST_MOTION || largest > CUT {
            continue;
        }
        check.moving_groups += 1;
        check.film_groups += u32::from(smallest < 0.5 * second);
    }
    check
}

#[cfg(test)]
#[path = "film_test.rs"]
mod tests;
