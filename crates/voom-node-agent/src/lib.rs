#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        reason = "tests favor unwrap over plumbing Result through fixture assertions"
    )
)]

pub mod child;
pub mod client;
pub mod commit;
pub mod config;
pub mod media;
mod original_swap;
mod quality_folders;
pub mod runtime;
pub mod scan_client;
pub mod scan_session;
mod tool_runs;
