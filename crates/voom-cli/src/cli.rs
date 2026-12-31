//! Clap command tree for the `voom` binary.
//!
//! The top-level [`Cli`] and [`Command`] live here; command payloads are split
//! by domain into submodules and re-exported flat so `voom_cli::cli::X` paths
//! stay stable. Value enums mirroring store/core vocabulary live in `vocab`.
use clap::{Parser, Subcommand};

mod execution;
mod external;
mod issue;
mod library;
mod policy;
mod profile;
mod scan_session;
mod vocab;

pub use execution::*;
pub use external::*;
pub use issue::*;
pub use library::*;
pub use policy::*;
pub use profile::*;
pub use scan_session::*;
pub use vocab::*;

#[derive(Parser, Debug)]
#[command(name = "voom", version, about = "VOOM control plane CLI", long_about = None)]
pub struct Cli {
    /// Override the database URL (default: XDG data dir).
    #[arg(long, env = "VOOM_DATABASE_URL", global = true)]
    pub database_url: Option<String>,

    /// Log level (error|warn|info|debug|trace).
    #[arg(long, default_value = "info", global = true, env = "VOOM_LOG_LEVEL")]
    pub log_level: String,

    /// Log format on stderr (text|json). Defaults to json so logs and command
    /// output are both machine-parseable.
    #[arg(
        long,
        value_enum,
        default_value_t = LogFormatArg::Json,
        global = true,
        env = "VOOM_LOG_FORMAT"
    )]
    pub log_format: LogFormatArg,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug, Clone)]
pub enum InventoryCommand {
    /// List inventory observations, including missing entries.
    List {
        #[arg(long)]
        root: u64,
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
        /// Literal substring of the provider-relative path.
        #[arg(long)]
        path: Option<String>,
        /// Verification state or latest request status.
        #[arg(long,value_parser=["verified","pending","stale","missing","ungrouped","oversize","waiting","admitted","running","retry","blocked","superseded","succeeded","failed","cancelled"])]
        state: Option<String>,
    },
    /// Select a complete inventory and configure the root's verification budget.
    Drain {
        #[arg(long)]
        root: u64,
        #[arg(long)]
        inventory_id: u64,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=9223372036854775807))]
        budget_bytes: u64,
        #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
        window_seconds: u32,
    },
    /// Pause new verifications on a configured root. Admitted work can finish.
    Pause {
        #[arg(long)]
        root: u64,
    },
    /// Resume verification and optionally raise the cap without resetting use.
    Resume {
        #[arg(long)]
        root: u64,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=9223372036854775807))]
        budget_bytes: Option<u64>,
    },
    /// Show verification coverage, exclusions and drain progress.
    Coverage {
        #[arg(long)]
        root: u64,
    },
    /// Show a queued or admitted scan request and its progress.
    Status {
        #[arg(long)]
        request_id: u64,
    },
    /// Stop a queued or active request, retaining accepted evidence.
    Cancel {
        #[arg(long)]
        request_id: u64,
    },
    /// Request full verification of one inventory entry and its sidecars.
    Verify {
        #[arg(long)]
        id: u64,
    },
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Print build version, semver, git SHA, and dirty flag.
    Version,
    /// Report database health without applying migrations.
    Health,
    /// Apply pending migrations idempotently.
    Init,
    /// Generate or inspect execution plans.
    #[command(subcommand)]
    Plan(PlanCommand),
    /// Generate, apply, or execute compliance reports.
    #[command(subcommand)]
    Compliance(ComplianceCommand),
    /// Manage policy documents and input sets.
    #[command(subcommand)]
    Policy(PolicyCommand),
    /// Register and manage execution nodes.
    #[command(subcommand)]
    Node(NodeCommand),
    /// Manage durable video encode profiles.
    #[command(subcommand)]
    Profile(ProfileCommand),
    /// Manage durable quality scoring profiles.
    #[command(subcommand)]
    ScoringProfile(ScoringProfileCommand),
    /// Register and inspect workers.
    #[command(subcommand)]
    Worker(WorkerCommand),
    /// Inspect scheduler state.
    #[command(subcommand)]
    Scheduler(SchedulerCommand),
    /// Inspect the append-only durable event journal.
    #[command(subcommand)]
    Event(EventCommand),
    /// Inspect durable jobs (operator-initiated units of work).
    #[command(subcommand)]
    Job(JobCommand),
    /// Inspect durable tickets (scheduled units of execution).
    #[command(subcommand)]
    Ticket(TicketCommand),
    /// Stage, verify, commit, or inspect artifacts.
    #[command(subcommand)]
    Artifact(ArtifactCommand),
    /// Request a durable scan run for a node-owned storage root.
    Scan {
        #[arg(long)]
        root: u64,
        /// Exit after requesting; do not poll the session to its terminal state.
        #[arg(long)]
        no_wait: bool,
        /// Record metadata without reading media payloads or reconciling verified locations.
        #[arg(long)]
        inventory_only: bool,
    },
    /// Browse or verify movies discovered by a storage owner.
    #[command(subcommand)]
    Inventory(InventoryCommand),
    /// Request, inspect, reconcile, or cancel durable scan sessions.
    #[command(subcommand)]
    ScanSession(ScanSessionCommand),
    /// Show how a file came to be.
    #[command(subcommand)]
    File(FileCommand),
    /// Work with the originals of converted files.
    #[command(subcommand)]
    Original(OriginalCommand),
    /// Score converted files against their originals.
    #[command(subcommand)]
    Quality(QualityCommand),
    /// List and inspect asset bundles and their members.
    #[command(subcommand)]
    Bundle(BundleCommand),
    /// List and inspect durable backup records.
    #[command(subcommand)]
    Backup(BackupCommand),
    /// Manage libraries and their roots (durable scan configuration).
    #[command(subcommand)]
    Library(LibraryCommand),
    /// Manage durable scheduling policy records.
    #[command(subcommand)]
    SchedulingPolicy(SchedulingPolicyCommand),
    /// Manage durable safety policy records.
    #[command(subcommand)]
    SafetyPolicy(SafetyPolicyCommand),
    /// List, inspect, and transition durable issues.
    #[command(subcommand)]
    Issue(IssueCommand),
    /// Acquire, release, force-release, and list manual use-lease locks.
    #[command(subcommand)]
    Lease(LeaseCommand),
    /// Register, inspect, health-check, sync, and manage path mappings for
    /// external systems.
    #[command(subcommand)]
    ExternalSystem(ExternalSystemCommand),
}

#[cfg(test)]
#[path = "cli_test.rs"]
mod tests;
