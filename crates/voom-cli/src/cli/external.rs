use clap::Subcommand;

use super::vocab::{ExternalSystemKindArg, PathVisibilityArg};

#[derive(Subcommand, Debug, Clone)]
pub enum ExternalSystemCommand {
    /// Register an external system (health starts unknown).
    Register(ExternalSystemFields),
    /// List active external systems.
    List,
    /// Show one external system by id.
    Show {
        #[arg(long)]
        id: u64,
    },
    /// Probe and record an external system's health.
    HealthCheck {
        #[arg(long)]
        id: u64,
    },
    /// Run a read-only sync against an external system.
    Sync {
        #[arg(long)]
        id: u64,
    },
    /// Show the latest sync report for an external system.
    SyncReport {
        #[arg(long)]
        id: u64,
    },
    /// Create, list, show, update, and delete path mappings.
    #[command(subcommand)]
    PathMapping(ExternalPathMappingCommand),
}

/// Fields for registering an external system. `connection_profile` and
/// `rate_limit_config` are opaque JSON documents.
#[derive(clap::Args, Debug, Clone)]
pub struct ExternalSystemFields {
    #[arg(long, value_enum)]
    pub kind: ExternalSystemKindArg,
    #[arg(long)]
    pub display_name: String,
    /// Opaque JSON connection profile (host, sections, …). Defaults to `{}`.
    #[arg(long, default_value = "{}")]
    pub connection_profile: String,
    /// Reference to an out-of-band secret (never the secret itself).
    #[arg(long, default_value = "")]
    pub auth_ref: String,
    /// Opaque JSON rate-limit config. Defaults to `{}`.
    #[arg(long, default_value = "{}")]
    pub rate_limit_config: String,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ExternalPathMappingCommand {
    /// Create a path mapping for a system.
    Create(ExternalPathMappingFields),
    /// List active path mappings for a system.
    List {
        #[arg(long)]
        system_id: u64,
    },
    /// Show one path mapping by id.
    Show {
        #[arg(long)]
        id: u64,
    },
    /// Update mutable fields of a path mapping.
    Update(ExternalPathMappingUpdateFields),
    /// Delete (retire) a path mapping by id.
    Delete {
        #[arg(long)]
        id: u64,
    },
}

/// Fields for creating a path mapping.
#[derive(clap::Args, Debug, Clone)]
pub struct ExternalPathMappingFields {
    #[arg(long)]
    pub system_id: u64,
    #[arg(long)]
    pub internal_prefix: String,
    #[arg(long)]
    pub external_prefix: String,
    #[arg(long, value_enum, default_value_t = PathVisibilityArg::ReadOnly)]
    pub visibility: PathVisibilityArg,
}

/// Fields for a partial path-mapping update. Absent flags leave a field
/// unchanged.
#[derive(clap::Args, Debug, Clone)]
pub struct ExternalPathMappingUpdateFields {
    #[arg(long)]
    pub id: u64,
    #[arg(long)]
    pub internal_prefix: Option<String>,
    #[arg(long)]
    pub external_prefix: Option<String>,
    #[arg(long, value_enum)]
    pub visibility: Option<PathVisibilityArg>,
}
