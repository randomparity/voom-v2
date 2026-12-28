//! `voom` CLI entrypoint.
//!
//! Binary-owned unit tests live in `main_test.rs`; end-to-end tests live in `tests/`.
use std::future::Future;
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use voom_cli::cli::{Cli, Command, ComplianceCommand, PlanCommand};
use voom_cli::commands::{
    artifact, backup, bundle, compliance, event, external_system, file, health, init, issue, job,
    lease, library, node, original, plan, policy, profile, quality, safety_policy, scan,
    scan_session, scheduler, scheduling_policy, scoring_profile, ticket, version, worker,
};
use voom_cli::envelope::{Local, emit_err, emit_ok};
use voom_cli::logging;
use voom_control_plane::HealthPlane;
use voom_core::{Config, ErrorCode, VoomError};

#[derive(Debug, Serialize)]
struct HelpData {
    text: String,
}

/// Process exit codes used by the `voom` binary. The numeric values are
/// public contract: agents key on these.
///
/// Replaces the previous `Result<i32>` signature on `dispatch`, where
/// `u8::try_from(code).unwrap_or(2)` would silently clamp any future
/// out-of-range code to 2 — hiding the real exit.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq)]
enum Exit {
    Ok = 0,
    BadArgs = 1,
    Failure = 2,
}

impl Exit {
    /// Map an integer code returned by `health::run` / `init::run` (which
    /// keep `i32` for test ergonomics) into the typed exit set. Anything
    /// outside `{0, 1}` becomes `Failure` rather than being silently
    /// clamped to 2 — this is the explicit decision the old `unwrap_or(2)`
    /// hid.
    fn from_run_code(code: i32) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::BadArgs,
            _ => Self::Failure,
        }
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> ExitCode {
    // Use try_parse so clap errors flow through the JSON envelope writer
    // instead of clap's own stderr exit path — agents reading stdout must
    // never see a non-JSON line.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let kind = e.kind();
            if matches!(kind, clap::error::ErrorKind::DisplayHelp) {
                let data = HelpData {
                    text: e.render().to_string(),
                };
                let _ = emit_ok("help", data, None, Vec::new());
                return ExitCode::from(Exit::Ok as u8);
            }
            if matches!(kind, clap::error::ErrorKind::DisplayVersion) {
                match version::run() {
                    Ok(()) => return ExitCode::from(Exit::Ok as u8),
                    Err(err) => {
                        let _ = emit_err(
                            "version",
                            ErrorCode::Internal.as_str(),
                            err.to_string(),
                            Some("Could not emit version envelope".to_owned()),
                            None,
                        );
                        return ExitCode::from(Exit::Failure as u8);
                    }
                }
            }
            // DisplayHelpOnMissingArgumentOrSubcommand is deliberately NOT
            // treated as success: invoking `voom` with no subcommand is a
            // malformed call from an agent's perspective (no envelope on
            // stdout, no idea which command ran), so it falls through to the
            // BAD_ARGS arm below and exits 1.
            // Everything else is a user error — emit BAD_ARGS envelope.
            let _ = voom_cli::envelope::emit_err(
                "cli",
                ErrorCode::BadArgs.as_str(),
                e.to_string(),
                Some("Run `voom --help` for usage".into()),
                None,
            );
            return ExitCode::from(Exit::BadArgs as u8);
        }
    };
    logging::init(&cli.log_level, cli.log_format.to_core());

    let exit = match dispatch(cli).await {
        Ok(exit) => exit,
        Err(err) => {
            // Preserve VoomError codes through anyhow so a user-correctable
            // CONFIG_INVALID isn't collapsed into a generic INTERNAL envelope.
            let error_code = err
                .downcast_ref::<VoomError>()
                .map_or(ErrorCode::Internal, VoomError::error_code);
            let hint = if matches!(error_code, ErrorCode::Internal) {
                Some("Re-run with --log-level=debug and file a bug".to_owned())
            } else {
                None
            };
            let _ = emit_err("internal", error_code.as_str(), err.to_string(), hint, None);
            Exit::Failure
        }
    };
    ExitCode::from(exit as u8)
}

/// Resolve `Config` using the values clap already parsed, so we never re-read
/// `VOOM_LOG_LEVEL` or `VOOM_LOG_FORMAT` from the process environment after a
/// CLI override has won. Otherwise a stale invalid env value (e.g.
/// `VOOM_LOG_FORMAT=xml`) shadowed by `--log-format json` would still fail
/// here as `CONFIG_INVALID` even though the user supplied a valid value.
fn resolve_cfg(cli: &Cli) -> Result<Config, VoomError> {
    Config::resolve(
        cli.database_url.clone(),
        Some(cli.log_level.clone()),
        Some(cli.log_format.as_str().to_owned()),
    )
}

/// Resolve config, build the `Local` envelope block, and run one command.
///
/// Owns everything the per-command arms share: a config failure emits an error
/// envelope attributed to `command_name` and exits `Failure`; otherwise `run`
/// receives the database URL and `Local`, and its integer code maps to `Exit`.
async fn run_local<F, Fut>(cli: &Cli, command_name: &'static str, run: F) -> Result<Exit>
where
    F: FnOnce(String, Local) -> Fut,
    Fut: Future<Output = std::io::Result<i32>>,
{
    let cfg = match resolve_cfg(cli) {
        Ok(cfg) => cfg,
        Err(err) => {
            emit_err(command_name, err.code(), err.to_string(), None, None)?;
            return Ok(Exit::Failure);
        }
    };
    let local = Local {
        db_url: cfg.database_url.clone(),
        config_path: cfg.config_path.display().to_string(),
    };
    Ok(Exit::from_run_code(run(cfg.database_url, local).await?))
}

/// `run_local` for the common `<module>::run(db_url, local, command)` shape.
macro_rules! run_module {
    ($cli:expr, $name:literal, $module:ident, $command:expr) => {{
        let command = $command.clone();
        run_local($cli, $name, |db_url, local| async move {
            $module::run(&db_url, local, command).await
        })
        .await
    }};
}

async fn dispatch(cli: Cli) -> Result<Exit> {
    let cli = &cli;
    match &cli.command {
        Command::Version => {
            version::run()?;
            Ok(Exit::Ok)
        }
        Command::Health => run_local(cli, "health", run_health).await,
        Command::Init => {
            run_local(cli, "init", |db_url, local| async move {
                init::run(&db_url, local).await
            })
            .await
        }
        Command::Plan(PlanCommand::DryRun {
            policy_file,
            input_fixture,
        }) => Ok(Exit::from_run_code(
            plan::dry_run(policy_file, input_fixture).await?,
        )),
        Command::Plan(PlanCommand::Show {
            policy_version_id,
            input_set_id,
        }) => {
            let (policy_version_id, input_set_id) = (*policy_version_id, *input_set_id);
            run_local(cli, "plan", |db_url, local| async move {
                plan::show(&db_url, local, policy_version_id, input_set_id).await
            })
            .await
        }
        Command::Compliance(command) => {
            let command = command.clone();
            run_local(cli, "compliance", |db_url, local| async move {
                run_compliance(&db_url, local, command).await
            })
            .await
        }
        Command::Inventory(command) => {
            let command = command.clone();
            run_local(cli, "inventory", |db_url, local| async move {
                scan::inventory(&db_url, local, command).await
            })
            .await
        }
        Command::Scan {
            root,
            no_wait,
            inventory_only,
        } => {
            let (root, no_wait, inventory_only) = (*root, *no_wait, *inventory_only);
            run_local(cli, "scan", |db_url, local| async move {
                scan::run(&db_url, local, root, no_wait, inventory_only).await
            })
            .await
        }
        Command::Policy(c) => run_module!(cli, "policy", policy, c),
        Command::Node(c) => run_module!(cli, "node", node, c),
        Command::Profile(c) => run_module!(cli, "profile", profile, c),
        Command::ScoringProfile(c) => run_module!(cli, "scoring-profile", scoring_profile, c),
        Command::Worker(c) => run_module!(cli, "worker", worker, c),
        Command::Scheduler(c) => run_module!(cli, "scheduler", scheduler, c),
        Command::Event(c) => run_module!(cli, "event", event, c),
        Command::Job(c) => run_module!(cli, "job", job, c),
        Command::Ticket(c) => run_module!(cli, "ticket", ticket, c),
        Command::Artifact(c) => run_module!(cli, "artifact", artifact, c),
        Command::ScanSession(c) => run_module!(cli, "scan-session", scan_session, c),
        Command::File(c) => run_module!(cli, "file", file, c),
        Command::Original(c) => run_module!(cli, "original", original, c),
        Command::Quality(c) => run_module!(cli, "quality", quality, c),
        Command::Bundle(c) => run_module!(cli, "bundle", bundle, c),
        Command::Backup(c) => run_module!(cli, "backup", backup, c),
        Command::Library(c) => run_module!(cli, "library", library, c),
        Command::SchedulingPolicy(c) => {
            run_module!(cli, "scheduling-policy", scheduling_policy, c)
        }
        Command::SafetyPolicy(c) => run_module!(cli, "safety-policy", safety_policy, c),
        Command::Issue(c) => run_module!(cli, "issue", issue, c),
        Command::Lease(c) => run_module!(cli, "lease", lease, c),
        Command::ExternalSystem(c) => run_module!(cli, "external-system", external_system, c),
    }
}

async fn run_health(db_url: String, local: Local) -> std::io::Result<i32> {
    match HealthPlane::open(&db_url).await {
        Ok(hp) => health::run(&hp, local).await,
        Err(err) => {
            // Share the hint mapper with `health::run` so the two
            // open-failure paths cannot give different operator
            // guidance for the same error code.
            let hint = health::voom_error_hint(&err);
            emit_err("health", err.code(), err.to_string(), hint, Some(local))?;
            Ok(Exit::Failure as i32)
        }
    }
}

async fn run_compliance(
    db_url: &str,
    local: Local,
    command: ComplianceCommand,
) -> std::io::Result<i32> {
    match command {
        ComplianceCommand::Report {
            policy_version_id,
            input_set_id,
            job_id,
        } => compliance::report(db_url, local, policy_version_id, input_set_id, job_id).await,
        ComplianceCommand::Apply {
            policy_version_id,
            input_set_id,
        } => compliance::apply(db_url, local, policy_version_id, input_set_id).await,
        ComplianceCommand::Execute {
            policy_version_id,
            input_set_id,
            resume_job_id,
            max_in_flight_files,
            accelerator_unavailable_timeout_seconds,
            output_dir,
            safety_policy,
            retest,
            replace_originals,
        } => {
            let args = compliance::ExecuteArgs {
                policy_version_id,
                input_set_id,
                resume_job_id,
                max_in_flight_files,
                accelerator_unavailable_timeout_seconds,
                output_dir,
                safety_policy,
                retest,
                replace_originals,
            };
            compliance::execute(db_url, local, args).await
        }
    }
}

#[cfg(test)]
#[path = "main_test.rs"]
mod tests;
