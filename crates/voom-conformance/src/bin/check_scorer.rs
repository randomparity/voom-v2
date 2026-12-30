//! Checks a program that scores quality for VOOM, see `docs/quality-scorers.md`.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command line tool prints its findings"
)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use voom_conformance::Harness;
use voom_conformance::scorer_suite::{LONGEST_SILENCE, ScoredFiles, run};
use voom_core::DeinterlaceMode;
use voom_worker_protocol::{PARALLEL_JOBS_ENV, PictureChanges, PictureSize};

/// Checks a program that scores quality for VOOM. Exits with 0 if it passed all checks, 2 if it
/// failed one, and 1 if the checks could not run.
#[derive(Debug, Parser)]
struct Args {
    /// A short video.
    #[arg(long)]
    original: PathBuf,
    /// The same video after a conversion.
    #[arg(long)]
    converted: PathBuf,
    /// How the conversion deinterlaced the video: `auto` or `film`.
    #[arg(long, default_value = "off", value_parser = DeinterlaceMode::parse)]
    deinterlace: DeinterlaceMode,
    /// The conversion changed the size of the picture to this one.
    #[arg(long, value_name = "WIDTHxHEIGHT", value_parser = size)]
    new_size: Option<PictureSize>,
    /// Same as `ffmpeg_bin` in the configuration of the node agent.
    #[arg(long, value_name = "PATH")]
    ffmpeg_bin: Option<PathBuf>,
    /// Same as `ffprobe_bin` in the configuration of the node agent.
    #[arg(long, value_name = "PATH")]
    ffprobe_bin: Option<PathBuf>,
    /// Same as `progress_idle_timeout_seconds` in the configuration of the node agent.
    #[arg(long, value_name = "SECONDS", default_value_t = LONGEST_SILENCE.as_secs())]
    longest_silence: u64,
    /// The program, as an absolute path, and its arguments.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

fn size(text: &str) -> Result<PictureSize, String> {
    text.split_once('x')
        .and_then(|(width, height)| {
            Some(PictureSize {
                width: width.parse().ok()?,
                height: height.parse().ok()?,
            })
        })
        .ok_or_else(|| "expected a size such as 1280x720".to_owned())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let (program, rest) = match args.command.split_first() {
        Some((program, rest)) if PathBuf::from(program).is_absolute() => (program, rest),
        _ => {
            eprintln!("the program must have an absolute path, as in the agent's configuration");
            return ExitCode::from(1);
        }
    };
    let mut harness = Harness::new(program)
        .args(rest.iter().cloned())
        .clean_env()
        .env(PARALLEL_JOBS_ENV, "1");
    for (tool, path) in [("FFMPEG", args.ffmpeg_bin), ("FFPROBE", args.ffprobe_bin)] {
        if let Some(path) = path {
            harness = harness
                .env(format!("VOOM_{tool}_BIN"), path.to_string_lossy())
                .env(format!("VOOM_{tool}_PROFILE"), "native");
        }
    }
    let files = ScoredFiles {
        converted: args.converted,
        original: args.original,
        changes: PictureChanges {
            deinterlace: args.deinterlace,
            new_size: args.new_size,
        },
    };
    let report = match run(&harness, &files, Duration::from_secs(args.longest_silence)).await {
        Ok(report) => report,
        Err(problem) => {
            eprintln!("the checks could not run: {problem}");
            return ExitCode::from(1);
        }
    };
    for scores in &report.scores {
        for (measure, value) in &scores.values {
            println!("{}.{measure} = {value}", scores.scorer);
        }
    }
    let result = report.checks;
    for name in &result.passed {
        println!("ok      {name}");
    }
    for (name, problem) in &result.failed {
        println!("FAILED  {name}: {problem}");
    }
    println!(
        "{} passed, {} failed",
        result.passed.len(),
        result.failed.len()
    );
    ExitCode::from(if result.all_passed() { 0 } else { 2 })
}
