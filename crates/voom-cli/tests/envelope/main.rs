//! CLI envelope and argument-contract tests, linked as one integration binary.

#![expect(
    clippy::module_inception,
    reason = "several files keep their original inner `mod <file>` wrapper so snapshot names stay stable"
)]

mod artifact_envelope;
mod backup_envelope;
mod bad_args_envelope;
mod build_script;
mod bundle_envelope;
mod compliance_envelope;
mod external_system_envelope;
mod file_envelope;
mod global_flags_envelope;
mod health_envelope;
mod init_envelope;
mod inspection_envelope;
mod issue_envelope;
mod job_cancel_envelope;
mod lease_envelope;
mod library_envelope;
mod log_format_env_override;
mod node_envelope;
mod plan_envelope;
mod policy_envelope;
mod profile_envelope;
mod safety_policy_envelope;
mod scan_envelope;
mod scan_session_envelope;
mod scheduler_envelope;
mod scheduling_policy_envelope;
mod scoring_profile_envelope;
mod version_envelope;
mod worker_envelope;
