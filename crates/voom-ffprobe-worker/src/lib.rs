//! FFprobe-backed worker operations for media metadata inspection.
//!
//! The crate runs ffprobe, normalizes its JSON output, observes input file
//! facts, and exposes worker-protocol handlers for probe-file dispatch.

pub mod ffprobe;
#[cfg(target_os = "linux")]
mod guard;
pub mod handler;
pub mod normalize;
pub mod observe;
mod video_facts;

pub use ffprobe::{
    FFPROBE_BIN_ENV, FfprobeConfig, FfprobeConfigError, FfprobeError, run_ffprobe_json,
};
pub use handler::operation_handler;
pub use normalize::{WorkerError, normalize_ffprobe_json};
pub use observe::observe_file_facts;
