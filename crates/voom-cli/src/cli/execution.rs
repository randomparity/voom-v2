use std::path::PathBuf;

use clap::{Subcommand, ValueEnum};

use super::vocab::{
    JobStateArg, LeaseStateArg, LocalWorkerKindArg, NodeKindArg, NodeStatusArg, TicketStateArg,
    WorkerKindArg, WorkerStatusArg,
};

#[derive(Subcommand, Debug, Clone)]
pub enum NodeCommand {
    /// Register a node and print its one-time bearer token.
    Register {
        #[arg(long)]
        name: String,
        #[arg(long)]
        kind: NodeKindArg,
        #[arg(long)]
        heartbeat_ttl_seconds: Option<u32>,
    },
    /// Record a node heartbeat using exactly one token source.
    Heartbeat {
        #[arg(long)]
        node_id: u64,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        token_env: Option<String>,
        #[arg(long)]
        token_stdin: bool,
    },
    /// List nodes, optionally filtered by status.
    List {
        #[arg(long)]
        status: Option<NodeStatusArg>,
    },
    /// Inspect node-agent process incarnations.
    #[command(subcommand)]
    Incarnation(NodeIncarnationCommand),
    /// Show one node.
    Show {
        #[arg(long)]
        node_id: u64,
    },
    /// Retire a node using an expected epoch.
    Retire {
        #[arg(long)]
        node_id: u64,
        #[arg(long)]
        expected_epoch: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum NodeIncarnationCommand {
    /// List one node's incarnation history newest first.
    List {
        #[arg(long)]
        node_id: u64,
        #[arg(
            long,
            default_value_t = 100,
            value_parser = clap::value_parser!(u32).range(1..=1_000)
        )]
        limit: u32,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum WorkerCommand {
    /// Register a worker for a node using exactly one node token source.
    Register {
        #[arg(long)]
        node_id: u64,
        #[arg(long)]
        name: String,
        #[arg(long)]
        kind: WorkerKindArg,
        #[arg(long)]
        capability: Vec<String>,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        token_env: Option<String>,
        #[arg(long)]
        token_stdin: bool,
    },
    /// List workers, optionally filtered by status.
    List {
        #[arg(long)]
        status: Option<WorkerStatusArg>,
    },
    /// Show one worker.
    Show {
        #[arg(long)]
        worker_id: u64,
    },
    /// Launch a bundled mutation worker locally, register it, and supervise it (foreground).
    RunLocal {
        #[arg(long)]
        kind: LocalWorkerKindArg,
        #[arg(long, conflicts_with_all = ["vaapi_device", "videotoolbox"])]
        nvidia_device: Option<String>,
        #[arg(
            long,
            requires = "nvidia_device",
            value_parser = clap::value_parser!(u32).range(1..=16)
        )]
        nvidia_max_sessions: Option<u32>,
        #[arg(long, conflicts_with_all = ["nvidia_device", "videotoolbox"])]
        vaapi_device: Option<String>,
        #[arg(
            long,
            requires = "vaapi_device",
            value_parser = clap::value_parser!(u32).range(1..=16)
        )]
        vaapi_max_sessions: Option<u32>,
        #[arg(long, conflicts_with_all = ["nvidia_device", "vaapi_device"])]
        videotoolbox: bool,
        #[arg(
            long,
            requires = "videotoolbox",
            value_parser = clap::value_parser!(u32).range(1..=16)
        )]
        videotoolbox_max_sessions: Option<u32>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum SchedulerCommand {
    /// Inspect scheduler decisions.
    #[command(subcommand)]
    Decisions(SchedulerDecisionCommand),
    /// Inspect scheduler execution leases (the `leases` table). Distinct from
    /// the operator use-lease `voom lease` command.
    #[command(subcommand)]
    Leases(SchedulerLeaseCommand),
}

#[derive(Subcommand, Debug, Clone)]
pub enum SchedulerLeaseCommand {
    /// List scheduler leases, optionally filtered by state.
    List {
        #[arg(long)]
        state: Option<LeaseStateArg>,
        /// Keyset cursor: return leases after this id (`next_cursor` from a
        /// prior page). See ADR 0031.
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Show one scheduler lease.
    Show {
        #[arg(long)]
        lease_id: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum EventCommand {
    /// List durable events, newest first. Filter by kind, subject, and an
    /// occurred-at window; page with `--after-id` (ADR 0031).
    List {
        /// Event kind wire token, e.g. `ticket.leased` (see the event taxonomy).
        #[arg(long)]
        kind: Option<String>,
        /// Subject-type wire token, e.g. `ticket`, `lease`, `node`.
        #[arg(long)]
        subject_type: Option<String>,
        /// Subject id (requires the matching `--subject-type` to be meaningful).
        #[arg(long)]
        subject_id: Option<u64>,
        /// Inclusive lower bound on occurred-at (RFC 3339, e.g.
        /// `2026-07-02T00:00:00Z`).
        #[arg(long)]
        since: Option<String>,
        /// Inclusive upper bound on occurred-at (RFC 3339).
        #[arg(long)]
        until: Option<String>,
        /// Keyset cursor: return events after this id (`next_cursor` from a
        /// prior page).
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Show one event by id.
    Show {
        #[arg(long)]
        event_id: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum JobCommand {
    /// List durable jobs, newest first, optionally filtered by state.
    List {
        #[arg(long)]
        state: Option<JobStateArg>,
        /// Keyset cursor: return jobs after this id (`next_cursor` from a prior
        /// page). See ADR 0031.
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Show one job by id.
    Show {
        #[arg(long)]
        job_id: u64,
    },
    /// Cancel one open job and record the operator's reason.
    Cancel {
        #[arg(long)]
        job_id: u64,
        #[arg(long)]
        reason: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum TicketCommand {
    /// List durable tickets, newest first, optionally filtered by state.
    List {
        #[arg(long)]
        state: Option<TicketStateArg>,
        /// Keyset cursor: return tickets after this id (`next_cursor` from a
        /// prior page). See ADR 0031.
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Show one ticket by id.
    Show {
        #[arg(long)]
        ticket_id: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ArtifactCommand {
    /// Verify the live staging bytes for an artifact handle.
    Verify {
        #[arg(long)]
        artifact_handle_id: u64,
        /// Staging directory the artifact must reside within. The worker
        /// rejects any artifact path not contained by this root.
        #[arg(long)]
        staging_root: PathBuf,
    },
    /// Promote a verified staged artifact to an add-only target path.
    Commit {
        #[arg(long)]
        artifact_handle_id: u64,
        #[arg(long)]
        target_path: PathBuf,
    },
    /// Re-drive a commit left in `recovery_required` back to completion.
    RecoverCommit {
        #[arg(long)]
        artifact_handle_id: u64,
        /// Abandon this exact intent without preparing a successor, if it has not started or its
        /// job has lost its lease. The artifact becomes failed and no file is touched (ADR 0139).
        #[arg(long, value_parser = clap::value_parser!(u64).range(..=i64::MAX.unsigned_abs()))]
        abort_intent: Option<u64>,
    },
    /// Abandon one stranded extraction group: abort every member intent, fail
    /// every member commit and release the operation (ADR 0139, ADR 0148).
    AbandonExtractionGroup {
        /// The `audio_extract_operations` id that names the group.
        #[arg(long, value_parser = clap::value_parser!(u64).range(..=i64::MAX.unsigned_abs()))]
        operation_id: u64,
        /// The group's current dispatch generation; any other value is refused.
        #[arg(long)]
        dispatch_generation: u32,
    },
    /// List artifact handles, optionally filtered by inspection state.
    List {
        #[arg(long)]
        state: Option<ArtifactStateArg>,
        /// Keyset cursor: return handles after this id (`next_cursor` from a
        /// prior page). See ADR 0031.
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Show one artifact handle.
    Show {
        #[arg(long)]
        artifact_handle_id: u64,
    },
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
pub enum ArtifactStateArg {
    Staged,
    Verified,
    Committed,
    Failed,
    RecoveryRequired,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SchedulerDecisionCommand {
    /// List scheduler decisions.
    List {
        #[arg(long)]
        ticket_id: Option<u64>,
        #[arg(long)]
        worker_id: Option<u64>,
        #[arg(long)]
        node_id: Option<u64>,
        #[arg(long)]
        outcome: Option<SchedulerDecisionOutcomeArg>,
        /// Keyset cursor: return decisions after this id (`next_cursor` from a
        /// prior page). See ADR 0031.
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Show one scheduler decision.
    Show {
        #[arg(long)]
        decision_id: u64,
    },
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
pub enum SchedulerDecisionOutcomeArg {
    Selected,
    Idle,
    NoEligibleCandidate,
    Rejected,
}
