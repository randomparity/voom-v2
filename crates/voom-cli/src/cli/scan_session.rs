use clap::Subcommand;

use super::vocab::ScanSessionStatusArg;

#[derive(Subcommand, Debug, Clone)]
pub enum ScanSessionCommand {
    /// Request a durable scan session without scheduling scan work.
    Request {
        #[arg(long)]
        root: u64,
        #[arg(
            long,
            default_value_t = 300,
            value_parser = clap::value_parser!(u32).range(1..=86_400)
        )]
        idle_timeout_seconds: u32,
    },
    /// Show one durable scan session.
    Show {
        #[arg(long)]
        id: u64,
    },
    /// List durable scan sessions in ascending ID order.
    List {
        #[arg(long)]
        root: Option<u64>,
        #[arg(long)]
        status: Option<ScanSessionStatusArg>,
        /// Return only sessions with an ID greater than this cursor.
        #[arg(long)]
        after: Option<u64>,
        #[arg(
            long,
            default_value_t = 50,
            value_parser = clap::value_parser!(u32).range(1..=100)
        )]
        limit: u32,
    },
    /// List successful absence-reconciliation evidence in location-ID order.
    Reconciliation {
        #[arg(long)]
        id: u64,
        /// Return only locations with an ID greater than this cursor.
        #[arg(long)]
        after: Option<u64>,
        #[arg(
            long,
            default_value_t = 50,
            value_parser = clap::value_parser!(u32).range(1..=100)
        )]
        limit: u32,
    },
    /// Cancel a requested or running session without reconciling absence.
    Cancel {
        #[arg(long)]
        id: u64,
        #[arg(long, value_parser = parse_scan_terminal_reason)]
        reason: String,
    },
}

fn parse_scan_terminal_reason(value: &str) -> Result<String, String> {
    voom_core::ScanTerminalReason::new(value.to_owned())
        .map(|reason| reason.as_str().to_owned())
        .map_err(|error| error.to_string())
}
