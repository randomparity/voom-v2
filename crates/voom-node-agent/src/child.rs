use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::net::{SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use secrecy::ExposeSecret;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinSet;
use voom_worker_protocol::{
    ClientHandle, HttpClient, LocalWorkerBound, MAX_FRAME_BYTES, PARALLEL_JOBS_ENV,
    STARTUP_REPORTS_ENV, VAAPI_PREFLIGHT_BUDGET, VIDEOTOOLBOX_PREFLIGHT_BUDGET,
    VideoAcceleratorDescriptor, WorkerCredentials, parse_startup_report,
};

use crate::config::{WorkerConfig, WorkerDependencyPaths};
use crate::tool_runs::{ToolRunQueue, ToolRunScope};
use voom_worker_protocol::startup::{
    FFMPEG_PROFILE_ENV, FFPROBE_PROFILE_ENV, ffmpeg_startup_timeout, ffprobe_startup_timeout,
};

/// Holds an accelerator and a full list of scorers.
const READINESS_LIMIT_BYTES: usize = 16 * 1024;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const NVIDIA_STARTUP_TIMEOUT: Duration = Duration::from_mins(5);
const RESTART_LIMIT: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildErrorKind {
    Startup,
    RestartExhausted,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildError {
    kind: ChildErrorKind,
    worker: String,
    message: String,
}

impl ChildError {
    fn startup(worker: &str, message: impl Into<String>) -> Self {
        Self {
            kind: ChildErrorKind::Startup,
            worker: worker.to_owned(),
            message: message.into(),
        }
    }

    fn shutdown(worker: &str, message: impl Into<String>) -> Self {
        Self {
            kind: ChildErrorKind::Shutdown,
            worker: worker.to_owned(),
            message: message.into(),
        }
    }

    fn restart_exhausted(worker: &str, message: impl Into<String>) -> Self {
        Self {
            kind: ChildErrorKind::RestartExhausted,
            worker: worker.to_owned(),
            message: message.into(),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> ChildErrorKind {
        self.kind
    }

    #[must_use]
    pub fn worker(&self) -> &str {
        &self.worker
    }
}

impl Display for ChildError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "worker {:?}: {}", self.worker, self.message)
    }
}

impl std::error::Error for ChildError {}

#[derive(Clone)]
pub struct ChildSpec {
    logical_name: String,
    program: PathBuf,
    args: Vec<OsString>,
    credentials: WorkerCredentials,
    dependencies: WorkerDependencyPaths,
    accelerator: Option<VideoAcceleratorDescriptor>,
    parallel_jobs: u32,
    /// The agent goes on without this worker when it does not start.
    only_scores: bool,
}

impl std::fmt::Debug for ChildSpec {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChildSpec")
            .field("logical_name", &self.logical_name)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("credentials", &self.credentials)
            .field("accelerator", &self.accelerator)
            .field("parallel_jobs", &self.parallel_jobs)
            .finish_non_exhaustive()
    }
}

impl ChildSpec {
    /// `parallel_jobs` is the number of jobs the whole node may run at once.
    #[must_use]
    pub fn from_worker(
        config: &WorkerConfig,
        credentials: WorkerCredentials,
        parallel_jobs: u32,
    ) -> Self {
        Self {
            logical_name: config.name.clone(),
            program: config.program.clone(),
            args: config.args.iter().map(OsString::from).collect(),
            dependencies: config.dependencies.clone(),
            accelerator: config.accelerator.clone(),
            credentials,
            parallel_jobs,
            only_scores: config.only_scores(),
        }
    }

    #[must_use]
    pub fn logical_name(&self) -> &str {
        &self.logical_name
    }

    #[must_use]
    pub fn credentials(&self) -> &WorkerCredentials {
        &self.credentials
    }
}

/// The process group a worker leads. It holds the tools the worker started, which outlive a
/// worker that was killed. Dropping this kills what is left of the group.
///
/// Drop it as soon as the worker has ended: the system may reuse the ID of an empty group.
struct ToolGroup(Pid);

impl ToolGroup {
    fn of(child: &Child) -> Option<Self> {
        let id = i32::try_from(child.id()?).ok()?;
        Pid::from_raw(id).map(Self)
    }
}

impl Drop for ToolGroup {
    fn drop(&mut self) {
        match kill_process_group(self.0, Signal::KILL) {
            // No process is left in the group. macOS answers PERM when only an ended one is.
            Ok(()) | Err(Errno::SRCH | Errno::PERM) => {}
            Err(error) => {
                tracing::warn!(
                    event = "worker_tools_not_stopped",
                    process_group = self.0.as_raw_pid(),
                    %error,
                    "could not stop the tools of an ended worker"
                );
            }
        }
    }
}

pub struct RunningChild {
    spec: ChildSpec,
    endpoint: SocketAddrV4,
    bound: LocalWorkerBound,
    client: Arc<HttpClient>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    tools: Option<ToolGroup>,
    reaped: bool,
}

impl std::fmt::Debug for RunningChild {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunningChild")
            .field("spec", &self.spec)
            .field("endpoint", &self.endpoint)
            .field("reaped", &self.reaped)
            .finish_non_exhaustive()
    }
}

impl RunningChild {
    #[must_use]
    pub fn spec(&self) -> &ChildSpec {
        &self.spec
    }

    #[must_use]
    pub const fn endpoint(&self) -> SocketAddrV4 {
        self.endpoint
    }

    /// What this worker stated at its start.
    #[must_use]
    pub const fn bound(&self) -> &LocalWorkerBound {
        &self.bound
    }

    #[must_use]
    pub fn client(&self) -> Arc<HttpClient> {
        Arc::clone(&self.client)
    }

    #[must_use]
    pub fn process_id(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    /// Observe a child exit without closing its parent-death pipe, then stop the tools it left.
    ///
    /// # Errors
    ///
    /// Returns [`ChildErrorKind::Shutdown`] when the operating system cannot wait for the child.
    pub async fn wait_for_exit(&mut self) -> Result<ExitStatus, ChildError> {
        let name = self.spec.logical_name.clone();
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| ChildError::shutdown(&name, "child was already reaped"))?;
        let status = child
            .wait()
            .await
            .map_err(|error| ChildError::shutdown(&name, format!("wait for exit: {error}")))?;
        self.reaped = true;
        self.tools.take();
        self.child.take();
        self.stdin.take();
        Ok(status)
    }

    async fn shutdown(
        &mut self,
        grace: Duration,
        reap_after_kill: Duration,
    ) -> Result<(), ChildError> {
        drop(self.stdin.take());
        // Ends with this call on every path, also when the caller abandons it.
        let _tools = self.tools.take();
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let name = self.spec.logical_name.clone();
        if let Ok(result) = tokio::time::timeout(grace, child.wait()).await {
            result.map_err(|error| {
                ChildError::shutdown(&name, format!("wait after stdin EOF: {error}"))
            })?;
        } else {
            child.start_kill().map_err(|error| {
                ChildError::shutdown(&name, format!("kill after shutdown timeout: {error}"))
            })?;
            reap_within(child.wait(), reap_after_kill, &name).await?;
        }
        self.reaped = true;
        Ok(())
    }
}

/// Collect a killed child's exit status, giving up after `bound`.
///
/// A `SIGKILL`ed child is already doomed and this wait only collects its status, so
/// abandoning it orphans nothing `SIGKILL` had not already claimed: `launch` sets
/// `.kill_on_drop(true)`, and init reaps the reparented process. Without the bound a
/// child in uninterruptible sleep pends here forever and takes the whole shutdown
/// tail with it. See `docs/adr/0088-bounded-node-agent-shutdown.md`.
async fn reap_within<F>(wait: F, bound: Duration, name: &str) -> Result<(), ChildError>
where
    F: Future<Output = std::io::Result<ExitStatus>>,
{
    match tokio::time::timeout(bound, wait).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(ChildError::shutdown(
            name,
            format!("reap after kill: {error}"),
        )),
        Err(_) => Err(ChildError::shutdown(
            name,
            format!("reap after kill: not reaped within {bound:?}"),
        )),
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.reaped {
            return;
        }
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.start_kill();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum StartupDeadline {
    BackendSpecific,
    #[cfg(all(test, target_os = "linux"))]
    Fixed(Duration),
}

impl StartupDeadline {
    fn timeout(self, accelerator: Option<&VideoAcceleratorDescriptor>) -> Duration {
        match self {
            #[cfg(all(test, target_os = "linux"))]
            Self::Fixed(timeout) => timeout,
            Self::BackendSpecific => match accelerator {
                Some(VideoAcceleratorDescriptor::Nvidia(_)) => NVIDIA_STARTUP_TIMEOUT,
                Some(VideoAcceleratorDescriptor::Vaapi(_)) => VAAPI_PREFLIGHT_BUDGET,
                Some(VideoAcceleratorDescriptor::VideoToolbox(_)) => VIDEOTOOLBOX_PREFLIGHT_BUDGET,
                None => STARTUP_TIMEOUT,
            },
        }
    }
    fn timeout_for(self, spec: &ChildSpec) -> Duration {
        let native = self.timeout(spec.accelerator.as_ref());
        if !matches!(self, Self::BackendSpecific) || spec.accelerator.is_some() {
            return native;
        }
        if spec.dependencies.ffmpeg_bin.is_some() {
            ffmpeg_startup_timeout(
                spec.dependencies.ffmpeg_profile,
                spec.dependencies.ffprobe_profile,
                native,
            )
        } else if spec.dependencies.ffprobe_bin.is_some() {
            ffprobe_startup_timeout(spec.dependencies.ffprobe_profile, native)
        } else {
            native
        }
    }
}

#[derive(Debug)]
pub struct ChildSupervisor {
    startup_deadline: StartupDeadline,
    shutdown_grace: Duration,
    reap_after_kill: Duration,
    restart_failures: HashMap<String, u8>,
    tool_runs: Option<ToolRunQueue>,
}

impl ChildSupervisor {
    #[must_use]
    pub fn new(shutdown_grace: Duration, reap_after_kill: Duration) -> Self {
        Self {
            startup_deadline: StartupDeadline::BackendSpecific,
            shutdown_grace,
            reap_after_kill,
            restart_failures: HashMap::new(),
            tool_runs: None,
        }
    }

    /// Ask each child to report its startup checks, and pass them on.
    #[must_use]
    pub(crate) fn with_tool_runs(mut self, tool_runs: ToolRunQueue) -> Self {
        self.tool_runs = Some(tool_runs);
        self
    }

    // Gated exactly like the module that uses it: `child_test.rs` is Linux-only, so a plain
    // `cfg(test)` leaves this with no callers on other targets and fails the dead-code lint.
    #[cfg(all(test, target_os = "linux"))]
    fn with_timeouts(
        startup_timeout: Duration,
        shutdown_grace: Duration,
        reap_after_kill: Duration,
    ) -> Self {
        Self {
            startup_deadline: StartupDeadline::Fixed(startup_timeout),
            shutdown_grace,
            reap_after_kill,
            restart_failures: HashMap::new(),
            tool_runs: None,
        }
    }

    /// Start and authenticate every configured child concurrently. A worker that only scores
    /// quality and does not start is left out.
    ///
    /// # Errors
    ///
    /// Returns the first startup error after terminating and reaping every started sibling.
    pub async fn start_all(&self, specs: Vec<ChildSpec>) -> Result<Vec<RunningChild>, ChildError> {
        let child_count = specs.len();
        let mut launches = JoinSet::new();
        for (index, spec) in specs.into_iter().enumerate() {
            let timeout = self.startup_deadline.timeout_for(&spec);
            let tool_runs = self.tool_runs.clone();
            launches.spawn(async move {
                let only_scores = spec.only_scores;
                (index, only_scores, launch(spec, timeout, tool_runs).await)
            });
        }

        let mut children = (0..child_count).map(|_| None).collect::<Vec<_>>();
        let mut first_error = None;
        while let Some(joined) = launches.join_next().await {
            match joined {
                Ok((index, _, Ok(child))) => children[index] = Some(child),
                Ok((_, true, Err(error))) => tracing::error!(
                    event = "scorer_worker_not_started",
                    %error,
                    "a worker that only scores quality did not start; the node agent goes on \
                     without it until it is started again"
                ),
                Ok((_, false, Err(error))) => {
                    first_error.get_or_insert(error);
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        ChildError::startup("unknown", format!("startup task failed: {error}"))
                    });
                }
            }
        }

        let started = children.into_iter().flatten().collect::<Vec<_>>();
        if let Some(error) = first_error {
            let _ = self.shutdown_all(started).await;
            return Err(error);
        }
        Ok(started)
    }

    /// Restart one fully specified child while retaining its identity.
    ///
    /// # Errors
    ///
    /// Returns [`ChildErrorKind::RestartExhausted`] on the third consecutive failed startup.
    pub async fn restart(&mut self, spec: &ChildSpec) -> Result<RunningChild, ChildError> {
        let startup_timeout = self.startup_deadline.timeout_for(spec);
        match launch(spec.clone(), startup_timeout, self.tool_runs.clone()).await {
            Ok(child) => {
                self.restart_failures.insert(spec.logical_name.clone(), 0);
                Ok(child)
            }
            Err(error) => {
                let failures = self
                    .restart_failures
                    .entry(spec.logical_name.clone())
                    .or_default();
                *failures = failures.saturating_add(1);
                if *failures >= RESTART_LIMIT {
                    Err(ChildError::restart_exhausted(
                        &spec.logical_name,
                        format!("three consecutive startup failures; last error: {error}"),
                    ))
                } else {
                    Err(error)
                }
            }
        }
    }

    /// Close every stdin watchdog concurrently, then kill and reap children that exceed grace.
    ///
    /// # Errors
    ///
    /// Returns the first shutdown error after attempting cleanup for every child.
    pub async fn shutdown_all(&self, children: Vec<RunningChild>) -> Result<(), ChildError> {
        let mut shutdowns = JoinSet::new();
        for mut child in children {
            let grace = self.shutdown_grace;
            let reap = self.reap_after_kill;
            shutdowns.spawn(async move { child.shutdown(grace, reap).await });
        }
        let mut first_error = None;
        while let Some(joined) = shutdowns.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        ChildError::shutdown("unknown", format!("shutdown task failed: {error}"))
                    });
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

fn worker_command(spec: &ChildSpec, reports_startup: bool) -> Command {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env_clear()
        .env("VOOM_WORKER_ID", spec.credentials.worker_id.0.to_string())
        .env(
            "VOOM_WORKER_EPOCH",
            spec.credentials.worker_epoch.to_string(),
        )
        .env(
            "VOOM_WORKER_SECRET",
            spec.credentials.secret.expose_secret(),
        )
        .env("VOOM_WORKER_BIND", "127.0.0.1:0")
        .env(PARALLEL_JOBS_ENV, spec.parallel_jobs.to_string())
        // Set only in coverage runs, where the child must know where to write its profile.
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .kill_on_drop(true);
    if reports_startup {
        command.env(STARTUP_REPORTS_ENV, "1");
    }
    apply_dependency_environment(&mut command, &spec.dependencies);
    apply_accelerator_environment(&mut command, spec.accelerator.as_ref());
    command
}

async fn launch(
    spec: ChildSpec,
    startup_timeout: Duration,
    tool_runs: Option<ToolRunQueue>,
) -> Result<RunningChild, ChildError> {
    if !spec.program.is_absolute() {
        return Err(ChildError::startup(
            &spec.logical_name,
            format!("program must be absolute: {}", spec.program.display()),
        ));
    }
    let mut command = worker_command(&spec, tool_runs.is_some());
    let tool_runs = tool_runs.map(|queue| queue.scope(spec.credentials.worker_id, None));
    let mut child = command.spawn().map_err(|error| {
        ChildError::startup(
            &spec.logical_name,
            format!("spawn {}: {error}", spec.program.display()),
        )
    })?;
    let tools = ToolGroup::of(&child);
    let Some(stdin) = child.stdin.take() else {
        kill_and_wait(&mut child).await;
        return Err(ChildError::startup(
            &spec.logical_name,
            "spawned child has no stdin watchdog",
        ));
    };
    let Some(stdout) = child.stdout.take() else {
        kill_and_wait(&mut child).await;
        return Err(ChildError::startup(
            &spec.logical_name,
            "spawned child has no stdout readiness pipe",
        ));
    };
    let (endpoint, bound) = read_verified_endpoint(
        &mut child,
        stdout,
        startup_timeout,
        &spec,
        tool_runs.as_ref(),
    )
    .await?;
    let client = Arc::new(HttpClient::new(SocketAddr::V4(endpoint)));
    if let Err(error) = client.handshake(voom_core::PROTOCOL_VERSION).await {
        kill_and_wait(&mut child).await;
        return Err(ChildError::startup(
            &spec.logical_name,
            format!("protocol handshake failed: {error}"),
        ));
    }
    if let Err(error) = client.identity(&spec.credentials).await {
        kill_and_wait(&mut child).await;
        return Err(ChildError::startup(
            &spec.logical_name,
            format!("worker identity proof failed: {error}"),
        ));
    }
    match child.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => {
            return Err(ChildError::startup(
                &spec.logical_name,
                format!("child exited during startup with {status}"),
            ));
        }
        Err(error) => {
            kill_and_wait(&mut child).await;
            return Err(ChildError::startup(
                &spec.logical_name,
                format!("inspect child after identity proof: {error}"),
            ));
        }
    }
    Ok(RunningChild {
        spec,
        endpoint,
        bound,
        client,
        child: Some(child),
        stdin: Some(stdin),
        tools,
        reaped: false,
    })
}

async fn read_verified_endpoint(
    child: &mut Child,
    stdout: ChildStdout,
    startup_timeout: Duration,
    spec: &ChildSpec,
    tool_runs: Option<&ToolRunScope>,
) -> Result<(SocketAddrV4, LocalWorkerBound), ChildError> {
    let readiness = match read_bound(stdout, startup_timeout, tool_runs).await {
        Ok(readiness) => readiness,
        Err(message) => {
            kill_and_wait(child).await;
            return Err(ChildError::startup(&spec.logical_name, message));
        }
    };
    if let Err(message) =
        validate_bound_accelerator(readiness.accelerator.as_ref(), spec.accelerator.as_ref())
    {
        kill_and_wait(child).await;
        return Err(ChildError::startup(&spec.logical_name, message));
    }
    let SocketAddr::V4(endpoint) = readiness.addr else {
        kill_and_wait(child).await;
        return Err(ChildError::startup(
            &spec.logical_name,
            "readiness address must be IPv4 loopback",
        ));
    };
    Ok((endpoint, readiness))
}

fn apply_dependency_environment(command: &mut Command, dependencies: &WorkerDependencyPaths) {
    for (name, path) in [
        ("VOOM_MKVMERGE_BIN", dependencies.mkvmerge_bin.as_ref()),
        ("VOOM_FFMPEG_BIN", dependencies.ffmpeg_bin.as_ref()),
        ("VOOM_FFPROBE_BIN", dependencies.ffprobe_bin.as_ref()),
        ("VOOM_NVIDIA_SMI_BIN", dependencies.nvidia_smi_bin.as_ref()),
    ] {
        if let Some(path) = path {
            command.env(name, path.as_os_str());
        }
    }
    if dependencies.ffmpeg_bin.is_some() {
        command.env(FFMPEG_PROFILE_ENV, dependencies.ffmpeg_profile.as_str());
    }
    if dependencies.ffprobe_bin.is_some() {
        command.env(FFPROBE_PROFILE_ENV, dependencies.ffprobe_profile.as_str());
    }
}

fn apply_accelerator_environment(
    command: &mut Command,
    accelerator: Option<&VideoAcceleratorDescriptor>,
) {
    let Some(accelerator) = accelerator else {
        return;
    };
    match accelerator {
        VideoAcceleratorDescriptor::Nvidia(nvidia) => {
            command
                .env("VOOM_NVIDIA_DEVICE", &nvidia.device_uuid)
                .env("VOOM_NVIDIA_MAX_SESSIONS", nvidia.max_sessions.to_string())
                .env("CUDA_VISIBLE_DEVICES", &nvidia.device_uuid);
        }
        VideoAcceleratorDescriptor::Vaapi(vaapi) => {
            command
                .env("VOOM_VAAPI_DEVICE", &vaapi.pci_address)
                .env("VOOM_VAAPI_MAX_SESSIONS", vaapi.max_sessions.to_string());
        }
        VideoAcceleratorDescriptor::VideoToolbox(videotoolbox) => {
            command
                .env("VOOM_VIDEOTOOLBOX_RESOURCE_ID", &videotoolbox.resource_id)
                .env(
                    "VOOM_VIDEOTOOLBOX_MAX_SESSIONS",
                    videotoolbox.max_sessions.to_string(),
                );
        }
    }
}

async fn read_bound(
    stdout: ChildStdout,
    startup_timeout: Duration,
    tool_runs: Option<&ToolRunScope>,
) -> Result<LocalWorkerBound, String> {
    tokio::time::timeout(startup_timeout, async move {
        let mut reader = BufReader::new(stdout);
        let mut bytes = Vec::new();
        let count = loop {
            bytes.clear();
            let count = (&mut reader)
                .take(MAX_FRAME_BYTES as u64)
                .read_until(b'\n', &mut bytes)
                .await
                .map_err(|error| format!("read readiness line: {error}"))?;
            if !pass_on_startup_report(&bytes, tool_runs) {
                break count;
            }
        };
        if count == 0 {
            return Err("child exited before readiness line".to_owned());
        }
        if bytes.len() > READINESS_LIMIT_BYTES {
            return Err(format!(
                "readiness line exceeds {READINESS_LIMIT_BYTES} bytes"
            ));
        }
        if bytes.last() != Some(&b'\n') {
            return Err("readiness output ended without a newline".to_owned());
        }
        bytes.pop();
        let line = std::str::from_utf8(&bytes)
            .map_err(|error| format!("readiness line is not UTF-8: {error}"))?;
        parse_bound_line(line).map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| format!("timed out after {startup_timeout:?} waiting for readiness"))?
}

/// Whether `line` reports a startup check. A damaged report does not stop the worker.
fn pass_on_startup_report(line: &[u8], tool_runs: Option<&ToolRunScope>) -> bool {
    let Some(tool_runs) = tool_runs else {
        return false;
    };
    match parse_startup_report(&String::from_utf8_lossy(line)) {
        Ok(None) => return false,
        Ok(Some(report)) => tool_runs.report(report),
        Err(error) => tracing::error!(%error, "unreadable startup tool-run report"),
    }
    true
}

/// Parse and validate the one-line worker readiness contract.
///
/// # Errors
///
/// Rejects malformed metadata, unknown fields, invalid accelerator declarations,
/// IPv6, non-loopback, and zero-port addresses.
pub fn parse_bound_line(line: &str) -> Result<LocalWorkerBound, ChildError> {
    let bound =
        LocalWorkerBound::parse(line).map_err(|message| ChildError::startup("unknown", message))?;
    let SocketAddr::V4(address) = bound.addr else {
        return Err(ChildError::startup(
            "unknown",
            "readiness address must be IPv4 loopback",
        ));
    };
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(ChildError::startup(
            "unknown",
            "readiness address must be IPv4 loopback with a nonzero port",
        ));
    }
    Ok(bound)
}

fn validate_bound_accelerator(
    actual: Option<&VideoAcceleratorDescriptor>,
    declared: Option<&VideoAcceleratorDescriptor>,
) -> Result<(), String> {
    if actual == declared {
        return Ok(());
    }
    Err(format!(
        "accelerator readiness metadata did not match activation declaration: \
         declared {declared:?}, child reported {actual:?}"
    ))
}

async fn kill_and_wait(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[cfg(all(test, target_os = "linux"))]
#[path = "child_test.rs"]
mod tests;
