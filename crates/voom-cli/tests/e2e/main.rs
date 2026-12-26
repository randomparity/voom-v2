//! Real-process and end-to-end CLI tests; `tests/support` compiles once for the group.

#[path = "../support/media_inspect.rs"]
mod media_inspect;
#[path = "../support/owner_node.rs"]
mod owner_node;
#[path = "../support/process.rs"]
mod process;
#[path = "../support/published_grammar_execution.rs"]
mod published_grammar_execution;
#[path = "../support/published_grammar_media.rs"]
mod published_grammar_media;
#[path = "../support/mod.rs"]
mod support;

mod chaos_librarian_e2e;
mod empty_scan_noop;
mod enospc;
mod lease_commit_gate_e2e;
mod media_snapshot_refresh;
mod multi_phase_flow;
mod multi_phase_preview_envelope;
mod operator_execution_e2e;
mod process_harness;
mod published_grammar_execution_e2e;
mod run_local_stdout_contract;
