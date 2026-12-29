//! Black-box harness that launches a worker binary and drives it
//! over the public `voom-worker-protocol`. Phase 1 design §4.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use secrecy::SecretString;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::time::timeout;
use voom_worker_protocol::{LocalWorkerBound, ScorerDescription, WorkerCredentials};

use crate::manifest::ActiveBinary;

/// How long the node agent waits for the start line.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Default, Clone)]
pub struct SuiteResult {
    pub passed: Vec<String>,
    pub failed: Vec<(String, String)>,
}

impl SuiteResult {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.passed.is_empty() && self.failed.is_empty()
    }

    #[must_use]
    pub fn all_passed(&self) -> bool {
        self.failed.is_empty()
    }

    pub fn pass(&mut self, name: impl Into<String>) {
        self.passed.push(name.into());
    }

    pub fn fail(&mut self, name: impl Into<String>, detail: impl Into<String>) {
        self.failed.push((name.into(), detail.into()));
    }

    pub fn extend(&mut self, other: Self) {
        self.passed.extend(other.passed);
        self.failed.extend(other.failed);
    }

    pub fn fail_if_empty_for(&mut self, binary_name: &str) {
        if self.is_empty() {
            self.fail(
                format!("{binary_name}::empty_suite"),
                "active binary executed zero conformance checks",
            );
        }
    }
}

#[derive(Debug, Clone)]
pub struct Harness {
    worker_binary: PathBuf,
    args: Vec<OsString>,
    clean_env: bool,
    extra_env: Vec<(String, String)>,
}

impl Harness {
    pub fn new(worker_binary: impl Into<PathBuf>) -> Self {
        Self {
            worker_binary: worker_binary.into(),
            args: Vec::new(),
            clean_env: false,
            extra_env: Vec::new(),
        }
    }

    #[must_use]
    pub fn args(mut self, args: impl IntoIterator<Item = OsString>) -> Self {
        self.args.extend(args);
        self
    }

    /// Hands on no variable of this process, not even `PATH`, as the node agent does. The exception is
    /// `LLVM_PROFILE_FILE`, which says where a program built for test coverage writes its counts.
    #[must_use]
    pub fn clean_env(mut self) -> Self {
        self.clean_env = true;
        self
    }

    #[must_use]
    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.extra_env.push((k.into(), v.into()));
        self
    }

    /// Spawn the worker binary and return a `WorkerLaunch` handle.
    pub async fn launch(&self) -> std::io::Result<WorkerLaunch> {
        let worker_id: u64 = 1;
        let worker_epoch: u64 = 0;
        // Sprint 2 generates a per-spawn random bearer value; for the
        // bootstrap echo-worker test path we use a deterministic
        // value so failure diagnostics are predictable.
        let bootstrap_bearer = "phase1-bootstrap-fixture".to_owned();

        let mut cmd = tokio::process::Command::new(&self.worker_binary);
        if self.clean_env {
            cmd.env_clear();
            // Set only in coverage runs, where the child must know where to write its profile.
            cmd.envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)));
        }
        cmd.args(&self.args)
            .env("VOOM_WORKER_SECRET", &bootstrap_bearer)
            .env("VOOM_WORKER_ID", worker_id.to_string())
            .env("VOOM_WORKER_EPOCH", worker_epoch.to_string())
            .env("VOOM_WORKER_BIND", "127.0.0.1:0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("missing stdin handle"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("missing stdout handle"))?;
        let limit = LocalWorkerBound::LONGEST_AGENT_LINE + 1;
        let mut reader = BufReader::new(stdout).take(limit as u64);
        let mut line = Vec::new();
        match timeout(STARTUP_TIMEOUT, reader.read_until(b'\n', &mut line)).await {
            Ok(Ok(0)) => return Err(std::io::Error::other("worker exited before BOUND line")),
            Ok(read) => read?,
            Err(_) => return Err(std::io::Error::other("timed out waiting for BOUND line")),
        };
        let started = start_line(&line)
            .map_err(|problem| std::io::Error::other(format!("unusable start line: {problem}")))?;

        let credentials = WorkerCredentials {
            worker_id: voom_core::WorkerId(worker_id),
            worker_epoch,
            secret: SecretString::from(bootstrap_bearer),
        };

        Ok(WorkerLaunch {
            child,
            bound: started.addr,
            scorers: started.scorers,
            stdin: Some(stdin),
            credentials,
        })
    }

    /// Run the typed conformance suite.
    pub async fn run_typed_suite(
        &self,
        launch: &mut WorkerLaunch,
        entry: &ActiveBinary,
    ) -> SuiteResult {
        crate::typed_suite::run(launch, entry).await
    }

    /// Run the raw-wire conformance suite.
    pub async fn run_raw_wire_suite(
        &self,
        launch: &mut WorkerLaunch,
        entry: &ActiveBinary,
    ) -> SuiteResult {
        crate::raw_wire_suite::run_active_worker(launch, entry).await
    }

    /// Convenience wrapper that runs both suites and merges results.
    pub async fn run_all(&self, launch: &mut WorkerLaunch, entry: &ActiveBinary) -> SuiteResult {
        let mut combined = self.run_typed_suite(launch, entry).await;
        combined.extend(self.run_raw_wire_suite(launch, entry).await);
        combined.fail_if_empty_for(&entry.name);
        combined
    }
}

/// Reads the start line by the rules of the node agent.
fn start_line(line: &[u8]) -> Result<LocalWorkerBound, String> {
    if line.len() > LocalWorkerBound::LONGEST_AGENT_LINE {
        return Err(format!(
            "it has more than {} bytes",
            LocalWorkerBound::LONGEST_AGENT_LINE
        ));
    }
    let line = line.strip_suffix(b"\n").ok_or("it has no line end")?;
    let line = std::str::from_utf8(line).map_err(|error| error.to_string())?;
    let started = LocalWorkerBound::parse(line)?;
    started.check_agent_address()?;
    if started.accelerator.is_some() {
        return Err("it names an accelerator that no configuration declares".to_owned());
    }
    Ok(started)
}

pub struct WorkerLaunch {
    pub child: Child,
    pub bound: SocketAddr,
    pub scorers: Vec<ScorerDescription>,
    pub stdin: Option<ChildStdin>,
    pub credentials: WorkerCredentials,
}

impl std::fmt::Debug for WorkerLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerLaunch")
            .field("bound", &self.bound)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "harness_test.rs"]
mod tests;

impl WorkerLaunch {
    /// Drop the stdin pipe (worker's parent-death watchdog sees EOF
    /// and self-exits), then await child exit within `grace`. On
    /// timeout, kill the child and report.
    pub async fn shutdown(mut self, grace: Duration) -> std::io::Result<std::process::ExitStatus> {
        drop(self.stdin.take());
        if let Ok(status) = timeout(grace, self.child.wait()).await {
            return status;
        }
        self.child.kill().await?;
        self.child.wait().await
    }
}
