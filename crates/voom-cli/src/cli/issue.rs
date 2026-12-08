use clap::{Subcommand, ValueEnum};

use super::vocab::{IssuePriorityArg, IssueSeverityArg, IssueStatusArg};

#[derive(Subcommand, Debug, Clone)]
pub enum IssueCommand {
    /// List issues, filtered and keyset-paginated by ascending id.
    List {
        #[arg(long)]
        status: Option<IssueStatusArg>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        priority: Option<IssuePriorityArg>,
        #[arg(long)]
        severity: Option<IssueSeverityArg>,
        /// Return only issues with id greater than this cursor (exclusive).
        #[arg(long)]
        after_id: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Show one issue by id.
    Show {
        #[arg(long)]
        issue_id: u64,
    },
    /// Override an issue's priority (stamps `priority_source = user`).
    Update {
        #[arg(long)]
        issue_id: u64,
        #[arg(long)]
        priority: IssuePriorityArg,
        #[arg(long)]
        priority_reason: Option<String>,
    },
    /// Resolve an issue.
    Resolve {
        #[arg(long)]
        issue_id: u64,
    },
    /// Suppress an issue for a number of days from now.
    Suppress {
        #[arg(long)]
        issue_id: u64,
        /// Days from now; capped at 100 years so the horizon cannot overflow
        /// `OffsetDateTime` (which would panic rather than emit an envelope).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=36_500))]
        days: u32,
    },
    /// Accept an issue (acknowledge without acting).
    Accept {
        #[arg(long)]
        issue_id: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum LeaseCommand {
    /// Acquire a blocking manual lock on a scope. A live manual lock fails any
    /// commit whose affected scope it overlaps, until it is released.
    Acquire {
        #[arg(long)]
        scope_type: LeaseScopeTypeArg,
        #[arg(long)]
        scope_id: u64,
        /// Identifies who holds the lock (operator name, ticket ref, ...).
        #[arg(long)]
        issuer_ref: String,
    },
    /// Release a manual lock you hold.
    Release {
        #[arg(long)]
        lease_id: u64,
    },
    /// Force-release a manual lock held by someone else. Records an audited
    /// override naming the actor and reason.
    ForceRelease {
        #[arg(long)]
        lease_id: u64,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        reason: String,
    },
    /// List live manual locks with their age (for forgotten-hold spotting).
    List,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
pub enum LeaseScopeTypeArg {
    Asset,
    Bundle,
    Version,
    Location,
}

impl LeaseScopeTypeArg {
    /// Pair the scope-type discriminant with a raw id into a `LeaseScope`.
    #[must_use]
    pub fn to_scope(self, id: u64) -> voom_store::repo::media::use_leases::LeaseScope {
        use voom_core::{BundleId, FileAssetId, FileLocationId, FileVersionId};
        use voom_store::repo::media::use_leases::LeaseScope;
        match self {
            Self::Asset => LeaseScope::Asset(FileAssetId(id)),
            Self::Bundle => LeaseScope::Bundle(BundleId(id)),
            Self::Version => LeaseScope::Version(FileVersionId(id)),
            Self::Location => LeaseScope::Location(FileLocationId(id)),
        }
    }
}
