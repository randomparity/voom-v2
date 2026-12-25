use std::path::PathBuf;

use clap::Subcommand;
use voom_control_plane::policy::{
    DEFAULT_ACCELERATOR_UNAVAILABLE_TIMEOUT_SECONDS, DEFAULT_MAX_IN_FLIGHT_FILES,
};

use super::vocab::{CommitModeArg, SchedulePriorityArg, VerificationLevelArg};

#[derive(Subcommand, Debug, Clone)]
pub enum SchedulingPolicyCommand {
    /// Create a scheduling policy.
    Create {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        display_name: String,
        #[arg(long)]
        priority: SchedulePriorityArg,
        /// Optional copy window as `HH:MM-HH:MM` (24-hour).
        #[arg(long)]
        copy_window: Option<String>,
        #[arg(long)]
        large_jobs_night_only: bool,
        #[arg(long)]
        pause_on_degraded_node: bool,
    },
    /// List scheduling policies.
    List,
    /// Show one scheduling policy by slug.
    Show {
        #[arg(long)]
        slug: String,
    },
    /// Replace every mutable field of an existing scheduling policy.
    Update {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        display_name: String,
        #[arg(long)]
        priority: SchedulePriorityArg,
        #[arg(long)]
        copy_window: Option<String>,
        #[arg(long)]
        large_jobs_night_only: bool,
        #[arg(long)]
        pause_on_degraded_node: bool,
    },
    /// Delete a scheduling policy by slug.
    Delete {
        #[arg(long)]
        slug: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum SafetyPolicyCommand {
    /// Create a safety policy.
    Create(SafetyPolicyFields),
    /// List safety policies.
    List,
    /// Show one safety policy by slug.
    Show {
        #[arg(long)]
        slug: String,
    },
    /// Replace every mutable field of an existing safety policy.
    Update(SafetyPolicyFields),
    /// Delete a safety policy by slug.
    Delete {
        #[arg(long)]
        slug: String,
    },
}

/// The full mutable field set of a safety policy, shared by `create` and the
/// full-replace `update`. Booleans default to false (absent flag) and the two
/// list-valued flags are repeatable.
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI mirror of the safety policy's four independent spec-mandated toggles"
)]
#[derive(clap::Args, Debug, Clone)]
pub struct SafetyPolicyFields {
    #[arg(long)]
    pub slug: String,
    #[arg(long)]
    pub display_name: String,
    /// Operation kinds the daemon may auto-execute (repeatable). Wire tokens,
    /// e.g. `remux`, `transcode_video`.
    #[arg(long = "auto-execute-operation")]
    pub auto_execute_operations: Vec<String>,
    /// Block every run that uses this policy, because VOOM makes no backups.
    #[arg(long)]
    pub backup_required: bool,
    #[arg(long)]
    pub approval_required: bool,
    /// Allowed commit modes (repeatable).
    #[arg(long = "allowed-commit-mode")]
    pub allowed_commit_modes: Vec<CommitModeArg>,
    #[arg(long, default_value_t = VerificationLevelArg::None)]
    pub verification_level: VerificationLevelArg,
    #[arg(long)]
    pub block_on_failed_records: bool,
    #[arg(long)]
    pub block_on_recovery_required_records: bool,
}

#[derive(Subcommand, Debug)]
pub enum PlanCommand {
    /// Generate a plan from a policy file and built-in input fixture.
    DryRun {
        #[arg(long)]
        policy_file: PathBuf,
        #[arg(long)]
        input_fixture: String,
    },
    /// Generate a plan from durable accepted policy and input rows.
    Show {
        #[arg(long)]
        policy_version_id: u64,
        #[arg(long)]
        input_set_id: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PolicyCommand {
    /// Manage policy input sets.
    #[command(subcommand)]
    Input(PolicyInputCommand),
    /// Create a policy document (with its initial accepted version) from a .voom file.
    Create {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        file: PathBuf,
    },
    /// Manage versions of an existing policy document.
    #[command(subcommand)]
    Version(PolicyVersionCommand),
    /// List policy documents.
    List,
    /// Show one policy document and its versions.
    Show {
        #[arg(long)]
        document_id: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PolicyVersionCommand {
    /// Add a new accepted version to an existing document from a .voom file.
    Add {
        #[arg(long)]
        document_id: u64,
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PolicyInputCommand {
    /// Create a policy input set from scan-created rows. Pass `--all` to cover
    /// every live video file, or the full single-file arg set for one file.
    CreateFromScan {
        #[arg(long)]
        slug: String,
        /// Whole-library mode: build from all live video file-versions.
        #[arg(long, conflicts_with_all = ["root", "file_version_id", "media_snapshot_id", "container", "video_codec"])]
        all: bool,
        /// Root-scoped mode: build from live video file-versions under this
        /// library root's canonical path.
        #[arg(long, conflicts_with_all = ["file_version_id", "media_snapshot_id", "container", "video_codec"])]
        root: Option<u64>,
        #[arg(long, requires_all = ["media_snapshot_id", "container", "video_codec"])]
        file_version_id: Option<u64>,
        #[arg(long)]
        media_snapshot_id: Option<u64>,
        #[arg(long)]
        container: Option<String>,
        #[arg(long)]
        video_codec: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ComplianceCommand {
    /// Generate a compliance report from durable policy and input rows
    /// (preview: `--policy-version-id` + `--input-set-id`), or read a completed
    /// run's durable per-phase chain (`--job-id`). Exactly one mode.
    Report {
        #[arg(long, requires = "input_set_id", conflicts_with = "job_id")]
        policy_version_id: Option<u64>,
        #[arg(long, requires = "policy_version_id", conflicts_with = "job_id")]
        input_set_id: Option<u64>,
        #[arg(long, conflicts_with_all = ["policy_version_id", "input_set_id"])]
        job_id: Option<u64>,
    },
    /// Apply compliance report findings to durable issues.
    Apply {
        #[arg(long)]
        policy_version_id: u64,
        #[arg(long)]
        input_set_id: u64,
    },
    /// Apply issues, then execute supported compliance work.
    Execute {
        #[arg(long)]
        policy_version_id: u64,
        #[arg(long)]
        input_set_id: u64,
        /// Reconcile against this prior job; stop its executor before resuming.
        #[arg(long)]
        resume_job_id: Option<u64>,
        /// Maximum number of files allowed to retain in-progress artifacts.
        #[arg(long, default_value_t = DEFAULT_MAX_IN_FLIGHT_FILES)]
        max_in_flight_files: usize,
        /// Seconds to wait for a previously advertised accelerator to return.
        #[arg(
            long,
            default_value_t = DEFAULT_ACCELERATOR_UNAVAILABLE_TIMEOUT_SECONDS,
            value_parser = clap::value_parser!(u64).range(301..)
        )]
        accelerator_unavailable_timeout_seconds: u64,
        /// Folder finished files are delivered to. When omitted, results stay in the
        /// library root's saved staging root (`library root update --staging-root`).
        #[arg(long)]
        output_dir: Option<std::path::PathBuf>,
        /// Slug of a safety policy to enforce fail-closed before dispatch. When
        /// omitted the manual execute path is unchanged.
        #[arg(long)]
        safety_policy: Option<String>,
        /// Convert videos again whose original an earlier run kept.
        #[arg(long)]
        retest: bool,
        /// Replace each original after its file is finished and compared with it, like `voom
        /// original replace`. Every library root of the files needs a holding time.
        #[arg(long)]
        replace_originals: bool,
    },
}
