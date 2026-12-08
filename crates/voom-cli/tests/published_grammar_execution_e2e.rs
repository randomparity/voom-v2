//! Real CLI/process-boundary acceptance for the complete published grammar
//! corpus.

#![expect(
    clippy::unwrap_used,
    reason = "integration tests fail loudly with scenario and child-process diagnostics"
)]

#[path = "support/media_inspect.rs"]
mod media_inspect;
#[path = "support/process.rs"]
mod process;
#[path = "support/published_grammar_execution.rs"]
mod published_grammar_execution;
#[path = "support/published_grammar_media.rs"]
mod published_grammar_media;

// Each scenario generates its own media and runs against its own database and
// owner emulator, so libtest executes the four in parallel.

#[test]
fn published_grammar_corpus_core_is_executable() {
    let _workers = published_grammar_execution::prepare_worker_binaries().unwrap();
    let media = published_grammar_media::generate_and_validate_core().unwrap();
    published_grammar_execution::execute_core(&media).unwrap();
}

#[test]
fn published_grammar_corpus_tracks_is_executable() {
    let _workers = published_grammar_execution::prepare_worker_binaries().unwrap();
    let media = published_grammar_media::generate_and_validate_tracks().unwrap();
    published_grammar_execution::execute_tracks(&media).unwrap();
}

#[test]
fn published_grammar_corpus_audio_is_executable() {
    let _workers = published_grammar_execution::prepare_worker_binaries().unwrap();
    let media = published_grammar_media::generate_and_validate_audio().unwrap();
    published_grammar_execution::execute_audio(&media).unwrap();
}

#[test]
fn published_grammar_corpus_control_flow_is_executable() {
    let _workers = published_grammar_execution::prepare_worker_binaries().unwrap();
    let media = published_grammar_media::generate_and_validate_control_flow().unwrap();
    published_grammar_execution::execute_control_flow(&media).unwrap();
}
