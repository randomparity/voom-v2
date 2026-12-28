use std::marker::PhantomData;
use std::time::Duration;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use reqwest::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};
use voom_core::ids::{ArtifactCommitIntentId, ArtifactCommitRecordId, OriginalSwapId};
use voom_core::quality_target::QualityMetric;
use voom_core::{
    ArtifactAccessMode, ArtifactHandleId, FailureClass, FileLocationId, FileVersionId, LeaseId,
    NodeId, NodeIncarnationEndReason, NodeIncarnationId, NodeIncarnationStatus, StorageRootId,
    TicketId, VoomError, WorkerId, WorkerReadiness,
};
use voom_worker_protocol::{
    OriginalSwapReport, OriginalSwapReportOutcome, OriginalSwapsOpenOutcome,
    OriginalSwapsOpenRequest, ScorerDescription, ToolRunBatch, ToolRunBatchOutcome,
    VideoAcceleratorDescriptor,
};

use crate::config::LoadedAgentConfig;

const RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const DEFAULT_MAXIMUM_ATTEMPTS: usize = 5;
const PROTOCOL_VERSION_HEADER: &str = "x-voom-protocol-version";

/// How long one HTTP attempt against the control plane may take before the
/// client abandons it.
///
/// This bounds a single attempt, not the logical call — a retried call can take
/// up to [`production_request_budget`]. Validated completion response windows
/// instead await the held lease under heartbeat and cancellation; they do not
/// extend the ordinary network failure budget.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct RetryRequest<T> {
    body: Vec<u8>,
    idempotency_key: String,
    request_hash: String,
    marker: PhantomData<T>,
}

impl<T: Serialize> RetryRequest<T> {
    /// Serialize and freeze a replayable request.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Config`] when the body cannot be encoded as JSON.
    pub fn new(idempotency_key: String, body: &T) -> Result<Self, VoomError> {
        if idempotency_key.is_empty() {
            return Err(VoomError::Config(
                "idempotency key must not be empty".to_owned(),
            ));
        }
        let body = serde_json::to_vec(body)
            .map_err(|error| VoomError::Config(format!("serialize request: {error}")))?;
        let request_hash = sha256_hex(&body);
        Ok(Self {
            body,
            idempotency_key,
            request_hash,
            marker: PhantomData,
        })
    }
}

impl<T> RetryRequest<T> {
    #[must_use]
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    #[must_use]
    pub fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }

    #[must_use]
    pub fn request_hash(&self) -> &str {
        &self.request_hash
    }
}

#[derive(Clone)]
pub struct ControlPlaneClient {
    http: reqwest::Client,
    base_url: reqwest::Url,
    node_token: SecretString,
    retry: RetrySettings,
}

#[derive(Debug, Clone, Copy)]
struct RetrySettings {
    initial_delay: Duration,
    maximum_delay: Duration,
    maximum_attempts: Option<usize>,
}

impl std::fmt::Debug for ControlPlaneClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlPlaneClient")
            .field("base_url", &self.base_url)
            .field("node_token", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl ControlPlaneClient {
    /// Build a fail-closed API client from validated agent configuration.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Config`] when the URL, custom CA, or HTTP client is invalid.
    pub fn from_config(config: &LoadedAgentConfig) -> Result<Self, VoomError> {
        Self::from_config_with_settings(
            config,
            RetrySettings {
                initial_delay: INITIAL_RETRY_DELAY,
                maximum_delay: MAX_RETRY_DELAY,
                maximum_attempts: Some(DEFAULT_MAXIMUM_ATTEMPTS),
            },
            REQUEST_TIMEOUT,
        )
    }

    /// Build a client that retries indefinitely for exceptional operator-directed recovery.
    ///
    /// # Errors
    ///
    /// Returns [`VoomError::Config`] when the URL, custom CA, or HTTP client is invalid.
    pub fn from_config_with_unbounded_retries(
        config: &LoadedAgentConfig,
    ) -> Result<Self, VoomError> {
        Self::from_config_with_settings(
            config,
            RetrySettings {
                initial_delay: INITIAL_RETRY_DELAY,
                maximum_delay: MAX_RETRY_DELAY,
                maximum_attempts: None,
            },
            REQUEST_TIMEOUT,
        )
    }

    fn from_config_with_settings(
        config: &LoadedAgentConfig,
        retry: RetrySettings,
        timeout: Duration,
    ) -> Result<Self, VoomError> {
        let base_url = reqwest::Url::parse(&config.config.control_plane_url).map_err(|error| {
            VoomError::Config(format!(
                "parse control_plane_url {:?}: {error}",
                config.config.control_plane_url
            ))
        })?;
        let mut builder = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(path) = &config.config.ca_cert {
            let pem = std::fs::read(path).map_err(|error| {
                VoomError::Config(format!("read CA certificate {}: {error}", path.display()))
            })?;
            let certificates = reqwest::Certificate::from_pem_bundle(&pem).map_err(|error| {
                VoomError::Config(format!("parse CA certificate {}: {error}", path.display()))
            })?;
            if certificates.is_empty() {
                return Err(VoomError::Config(format!(
                    "CA certificate {} contains no certificates",
                    path.display()
                )));
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        let http = builder
            .build()
            .map_err(|error| VoomError::Config(format!("build node-agent HTTP client: {error}")))?;
        Ok(Self {
            http,
            base_url,
            node_token: config.node_token.clone(),
            retry,
        })
    }

    /// Send a frozen request until it succeeds or a terminal response is received.
    ///
    /// # Errors
    ///
    /// Returns a typed [`VoomError`] for terminal HTTP status, invalid envelopes, and
    /// bounded-response violations. Transport failures and 408/429/5xx responses retry.
    pub async fn send<TResponse, TBody>(
        &self,
        path: &str,
        request: &RetryRequest<TBody>,
    ) -> Result<TResponse, VoomError>
    where
        TResponse: DeserializeOwned,
    {
        self.send_request(path, request, false).await
    }

    async fn send_completion_windows<TResponse: DeserializeOwned, TBody>(
        &self,
        path: &str,
        request: &RetryRequest<TBody>,
    ) -> Result<TResponse, VoomError> {
        self.send_request(path, request, true).await
    }

    async fn send_request<TResponse: DeserializeOwned, TBody>(
        &self,
        path: &str,
        request: &RetryRequest<TBody>,
        completion_windows: bool,
    ) -> Result<TResponse, VoomError> {
        let url = self.route_url(path)?;
        let mut attempt = 0_usize;
        let mut backoff = RetryBackoff::new(self.retry.initial_delay, self.retry.maximum_delay);
        loop {
            let result = self
                .send_attempt(url.clone(), request, completion_windows)
                .await;
            match result {
                AttemptResult::Complete(result) => return result,
                AttemptResult::CompletionWindowElapsed => {
                    tokio::task::yield_now().await;
                }
                AttemptResult::Retry(error) => {
                    attempt += 1;
                    if self
                        .retry
                        .maximum_attempts
                        .is_some_and(|maximum| attempt >= maximum)
                    {
                        return Err(VoomError::ExternalSystemUnavailable(format!(
                            "control-plane request exhausted after {attempt} attempts: {error}"
                        )));
                    }
                    let delay = {
                        let mut rng = StdRng::from_os_rng();
                        backoff.next_delay(&mut rng)
                    };
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn send_attempt<TResponse, TBody>(
        &self,
        url: reqwest::Url,
        request: &RetryRequest<TBody>,
        completion_windows: bool,
    ) -> AttemptResult<TResponse>
    where
        TResponse: DeserializeOwned,
    {
        let response = self
            .http
            .post(url)
            .bearer_auth(self.node_token.expose_secret())
            .header(
                PROTOCOL_VERSION_HEADER,
                voom_core::PROTOCOL_VERSION.to_string(),
            )
            .header("X-Voom-Idempotency-Key", request.idempotency_key())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(request.body().to_vec())
            .send()
            .await;
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                return AttemptResult::Retry(VoomError::ExternalSystemUnavailable(format!(
                    "control-plane request failed: {error}"
                )));
            }
        };
        let status = response.status();
        if completion_windows && status == StatusCode::REQUEST_TIMEOUT {
            return match read_bounded_body(&mut response)
                .await
                .and_then(|body| validate_completion_window(&body))
            {
                Ok(()) => AttemptResult::CompletionWindowElapsed,
                Err(error) => AttemptResult::Complete(Err(error)),
            };
        }
        if status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error()
        {
            return AttemptResult::Retry(retry_status_error(status));
        }
        if status.is_success()
            && let Err(error) = check_protocol_version(response.headers())
        {
            return AttemptResult::Complete(Err(error));
        }
        let body = match read_bounded_body(&mut response).await {
            Ok(body) => body,
            Err(error) => return AttemptResult::Complete(Err(error)),
        };
        AttemptResult::Complete(decode_envelope(status, &body))
    }

    fn route_url(&self, path: &str) -> Result<reqwest::Url, VoomError> {
        if !path.starts_with('/') || path.starts_with("//") {
            return Err(VoomError::Config(format!(
                "control-plane route must be an absolute path; got {path:?}"
            )));
        }
        let url = self.base_url.join(path).map_err(|error| {
            VoomError::Config(format!("join control-plane route {path:?}: {error}"))
        })?;
        if url.origin() != self.base_url.origin() {
            return Err(VoomError::Config(format!(
                "control-plane route escaped configured origin: {path:?}"
            )));
        }
        Ok(url)
    }

    pub async fn activate(
        &self,
        node_id: NodeId,
        request: &RetryRequest<ActivateRequest>,
    ) -> Result<ActivateOutcome, VoomError> {
        self.send(
            &format!("/v1/execution/node/{}/activate", node_id.0),
            request,
        )
        .await
    }

    pub async fn worker_readiness(
        &self,
        node_id: NodeId,
        worker_id: WorkerId,
        request: &RetryRequest<WorkerReadinessRequest>,
    ) -> Result<WorkerReadinessOutcome, VoomError> {
        self.send(
            &format!(
                "/v1/execution/node/{}/worker/{}/readiness",
                node_id.0, worker_id.0
            ),
            request,
        )
        .await
    }

    pub async fn deactivate(
        &self,
        node_id: NodeId,
        request: &RetryRequest<DeactivateRequest>,
    ) -> Result<DeactivateOutcome, VoomError> {
        self.send(
            &format!("/v1/execution/node/{}/deactivate", node_id.0),
            request,
        )
        .await
    }

    pub async fn node_heartbeat(
        &self,
        node_id: NodeId,
        request: &RetryRequest<NodeHeartbeatRequest>,
    ) -> Result<NodeHeartbeatOutcome, VoomError> {
        self.send(
            &format!("/v1/execution/node/{}/heartbeat", node_id.0),
            request,
        )
        .await
    }

    pub async fn acquire(
        &self,
        request: &RetryRequest<AcquireRequest>,
    ) -> Result<AcquireOutcome, VoomError> {
        self.send("/v1/execution/lease/acquire", request).await
    }

    pub async fn lease_heartbeat(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<LeaseHeartbeatRequest>,
    ) -> Result<LeaseHeartbeatOutcome, VoomError> {
        self.send(
            &format!("/v1/execution/lease/{}/heartbeat", lease_id.0),
            request,
        )
        .await
    }

    pub async fn complete(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<CompleteRequest>,
    ) -> Result<CompleteOutcome, VoomError> {
        self.send_completion_windows(
            &format!("/v1/execution/lease/{}/complete", lease_id.0),
            request,
        )
        .await
    }

    pub async fn fail(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<FailRequest>,
    ) -> Result<FailOutcome, VoomError> {
        self.send(&format!("/v1/execution/lease/{}/fail", lease_id.0), request)
            .await
    }

    pub async fn record_tool_runs(
        &self,
        request: &RetryRequest<ToolRunBatch>,
    ) -> Result<ToolRunBatchOutcome, VoomError> {
        self.send("/v1/execution/tool-runs", request).await
    }

    pub async fn commit_open(
        &self,
        request: &RetryRequest<CommitOpenRequest>,
    ) -> Result<CommitOpenOutcome, VoomError> {
        self.send("/v1/artifact/commit/open", request).await
    }

    pub async fn authorize_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitAuthorizeRequest>,
    ) -> Result<CommitAuthorizeOutcome, VoomError> {
        self.send(
            &format!("/v1/artifact/commit/{}/authorize", intent_id.0),
            request,
        )
        .await
    }

    pub async fn report_commit_applying(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitApplyingRequest>,
    ) -> Result<CommitApplyingOutcome, VoomError> {
        self.send(
            &format!("/v1/artifact/commit/{}/applying", intent_id.0),
            request,
        )
        .await
    }

    pub async fn report_commit_outcome(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitOutcomeRequest>,
    ) -> Result<CommitReceiptOutcome, VoomError> {
        self.send(
            &format!("/v1/artifact/commit/{}/outcome", intent_id.0),
            request,
        )
        .await
    }

    pub async fn complete_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        request: &RetryRequest<CommitCompleteRequest>,
    ) -> Result<CommitCompleteOutcome, VoomError> {
        self.send(
            &format!("/v1/artifact/commit/{}/complete", intent_id.0),
            request,
        )
        .await
    }

    pub async fn open_original_swaps(
        &self,
        request: &RetryRequest<OriginalSwapsOpenRequest>,
    ) -> Result<OriginalSwapsOpenOutcome, VoomError> {
        self.send("/v1/original-swap/open", request).await
    }

    pub async fn report_original_swap(
        &self,
        swap_id: OriginalSwapId,
        request: &RetryRequest<OriginalSwapReport>,
    ) -> Result<OriginalSwapReportOutcome, VoomError> {
        self.send(&format!("/v1/original-swap/{}/report", swap_id.0), request)
            .await
    }

    pub async fn complete_commit_group(
        &self,
        operation_id: voom_core::AudioExtractOperationId,
        request: &RetryRequest<CommitGroupCompleteRequest>,
    ) -> Result<voom_worker_protocol::CommitGroupCompleteOutcome, VoomError> {
        self.send(
            &format!("/v1/artifact/commit/group/{operation_id}/complete"),
            request,
        )
        .await
    }
}

enum AttemptResult<T> {
    CompletionWindowElapsed,
    Complete(Result<T, VoomError>),
    Retry(VoomError),
}

/// Worst-case wall clock of the ordinary control-plane failure/retry budget.
/// Healthy completion response windows are excluded: that await remains governed
/// by the source lease, operation claim, cancellation and terminal publication.
///
/// Every attempt is assumed to burn the full [`REQUEST_TIMEOUT`], and every
/// backoff to draw its ceiling. That is the number to compare against when
/// sizing anything that waits on a node agent — a supervisor's shutdown grace,
/// an operator runbook, or a test's hang guard. [`REQUEST_TIMEOUT`] alone
/// understates it by roughly a factor of five, which is how the guard in the
/// lifecycle suite came to be shorter than the call it was watching (#592).
#[must_use]
pub fn production_request_budget() -> Duration {
    retry_budget(
        DEFAULT_MAXIMUM_ATTEMPTS,
        REQUEST_TIMEOUT,
        INITIAL_RETRY_DELAY,
        MAX_RETRY_DELAY,
    )
}

/// Upper bound on `attempts` attempts plus the backoff between them.
///
/// [`RetryBackoff`] draws uniformly from `0..=ceiling`, so a ceiling is the most
/// any one sleep can contribute; summing the ceilings bounds the whole run.
fn retry_budget(
    attempts: usize,
    per_attempt: Duration,
    initial_delay: Duration,
    maximum_delay: Duration,
) -> Duration {
    let mut total = per_attempt.saturating_mul(u32::try_from(attempts).unwrap_or(u32::MAX));
    let mut ceiling = initial_delay;
    for _ in 1..attempts {
        total = total.saturating_add(ceiling);
        ceiling = ceiling.saturating_mul(2).min(maximum_delay);
    }
    total
}

struct RetryBackoff {
    ceiling: Duration,
    maximum: Duration,
}

impl RetryBackoff {
    const fn new(initial: Duration, maximum: Duration) -> Self {
        Self {
            ceiling: initial,
            maximum,
        }
    }

    fn next_delay(&mut self, rng: &mut impl Rng) -> Duration {
        let ceiling_nanos = u64::try_from(self.ceiling.as_nanos()).unwrap_or(u64::MAX);
        let delay = Duration::from_nanos(rng.random_range(0..=ceiling_nanos));
        self.ceiling = self.ceiling.saturating_mul(2).min(self.maximum);
        delay
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiEnvelope<T> {
    schema_version: String,
    command: String,
    status: String,
    data: Option<T>,
    warnings: Vec<String>,
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiError {
    code: String,
    message: String,
    hint: Option<String>,
}

async fn read_bounded_body(response: &mut reqwest::Response) -> Result<Vec<u8>, VoomError> {
    if response
        .content_length()
        .is_some_and(|length| length > RESPONSE_LIMIT_BYTES as u64)
    {
        return Err(VoomError::ExternalSystemUnavailable(format!(
            "control-plane response exceeds {RESPONSE_LIMIT_BYTES} bytes"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        VoomError::ExternalSystemUnavailable(format!("read control-plane response: {error}"))
    })? {
        if body.len().saturating_add(chunk.len()) > RESPONSE_LIMIT_BYTES {
            return Err(VoomError::ExternalSystemUnavailable(format!(
                "control-plane response exceeds {RESPONSE_LIMIT_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Refuse a control-plane answer from another protocol version (ADR 0123).
fn check_protocol_version(headers: &reqwest::header::HeaderMap) -> Result<(), VoomError> {
    let expected = voom_core::PROTOCOL_VERSION;
    let Some(raw) = headers.get(PROTOCOL_VERSION_HEADER) else {
        return Err(VoomError::Config(format!(
            "control-plane response omitted {PROTOCOL_VERSION_HEADER}; this node agent speaks \
             protocol {expected} and refuses a control plane from another release (ADR 0123)"
        )));
    };
    match raw
        .to_str()
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
    {
        Some(offered) if offered == expected => Ok(()),
        Some(offered) => Err(VoomError::Config(format!(
            "control plane speaks protocol {offered}; this node agent speaks protocol \
             {expected} (ADR 0123)"
        ))),
        None => Err(VoomError::Config(format!(
            "control-plane response carried a malformed {PROTOCOL_VERSION_HEADER} (ADR 0123)"
        ))),
    }
}

fn validate_completion_window(body: &[u8]) -> Result<(), VoomError> {
    let invalid = |message: String| {
        VoomError::ExternalSystemUnavailable(format!(
            "invalid completion timeout response: {message}"
        ))
    };
    let envelope: ApiEnvelope<serde_json::Value> =
        serde_json::from_slice(body).map_err(|error| invalid(error.to_string()))?;
    let error = envelope
        .error
        .ok_or_else(|| invalid("missing error".to_owned()))?;
    let code: voom_core::ErrorCode = serde_json::from_value(serde_json::Value::String(error.code))
        .map_err(|error| invalid(error.to_string()))?;
    if envelope.schema_version != "0"
        || envelope.status != "error"
        || envelope.data.is_some()
        || !matches!(
            envelope.command.as_str(),
            "execution.complete" | "api.request"
        )
        || code != voom_core::ErrorCode::RequestTimeout
    {
        return Err(invalid("inconsistent REQUEST_TIMEOUT envelope".to_owned()));
    }
    Ok(())
}

fn decode_envelope<T: DeserializeOwned>(status: StatusCode, body: &[u8]) -> Result<T, VoomError> {
    let envelope: ApiEnvelope<T> = serde_json::from_slice(body).map_err(|error| {
        VoomError::ExternalSystemUnavailable(format!(
            "decode control-plane response envelope: {error}"
        ))
    })?;
    if envelope.schema_version != "0" {
        return Err(VoomError::ExternalSystemUnavailable(format!(
            "unsupported control-plane schema_version {:?}",
            envelope.schema_version
        )));
    }
    if status.is_success() {
        if envelope.status != "ok" || envelope.error.is_some() {
            return Err(VoomError::ExternalSystemUnavailable(format!(
                "control-plane command {:?} returned an inconsistent success envelope",
                envelope.command
            )));
        }
        return envelope.data.ok_or_else(|| {
            VoomError::ExternalSystemUnavailable(format!(
                "control-plane command {:?} omitted success data",
                envelope.command
            ))
        });
    }
    let error = envelope.error.ok_or_else(|| {
        VoomError::ExternalSystemUnavailable(format!(
            "control-plane command {:?} omitted error details for HTTP {status}",
            envelope.command
        ))
    })?;
    let message = if let Some(hint) = error.hint {
        format!("{} ({hint})", error.message)
    } else {
        error.message
    };
    let _warnings = envelope.warnings;
    Err(map_terminal_error(status, &error.code, message))
}

fn map_terminal_error(status: StatusCode, code: &str, message: String) -> VoomError {
    match (status, code) {
        (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) | (_, "UNAUTHORIZED") => {
            VoomError::Unauthorized(message)
        }
        (StatusCode::CONFLICT, _) | (_, "CONFLICT") => VoomError::Conflict(message),
        (StatusCode::NOT_FOUND, _) | (_, "NOT_FOUND") => VoomError::NotFound(message),
        (StatusCode::BAD_REQUEST, _) | (_, "BAD_ARGS" | "CONFIG_INVALID") => {
            VoomError::Config(message)
        }
        _ => VoomError::ExternalSystemUnavailable(format!(
            "control-plane HTTP {status} ({code}): {message}"
        )),
    }
}

fn retry_status_error(status: StatusCode) -> VoomError {
    if status == StatusCode::TOO_MANY_REQUESTS {
        VoomError::ExternalSystemRateLimited(format!("control-plane HTTP {status}"))
    } else {
        VoomError::ExternalSystemUnavailable(format!("control-plane HTTP {status}"))
    }
}

fn sha256_hex(body: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(body);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerDeclaration {
    pub logical_name: String,
    pub operations: Vec<voom_core::OperationKind>,
    pub artifact_access: Vec<ArtifactAccessMode>,
    pub accelerator: Option<VideoAcceleratorDescriptor>,
    pub max_parallel: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StorageRootProof {
    pub storage_root_id: voom_core::StorageRootId,
    pub provider_locator: voom_core::ProviderLocator,
    pub activation_identity: String,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde calls skip_serializing_if with a reference"
)]
const fn is_one_job(max_parallel_jobs: &u32) -> bool {
    *max_parallel_jobs == 1
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActivateRequest {
    pub storage_roots: Vec<StorageRootProof>,
    /// Omitted at one job, which is what the control plane assumes: an agent
    /// that never raised the limit can then still activate against a control
    /// plane that predates this field and rejects unknown ones.
    #[serde(skip_serializing_if = "is_one_job")]
    pub max_parallel_jobs: u32,
    pub incarnation_id: NodeIncarnationId,
    pub workers: Vec<WorkerDeclaration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivatedWorker {
    pub logical_name: String,
    pub worker_id: WorkerId,
    pub worker_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivateOutcome {
    pub node_id: NodeId,
    pub node_epoch: u64,
    pub incarnation_id: NodeIncarnationId,
    pub heartbeat_ttl_seconds: u32,
    pub workers: Vec<ActivatedWorker>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerReadinessRequest {
    pub incarnation_id: NodeIncarnationId,
    pub readiness: WorkerReadiness,
    /// What a ready worker has proven; nothing for one that is not ready.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quality_metrics: Vec<QualityMetric>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scorers: Vec<ScorerDescription>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerReadinessOutcome {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
    pub worker_id: WorkerId,
    pub readiness: WorkerReadiness,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeactivateRequest {
    pub incarnation_id: NodeIncarnationId,
    pub reason: NodeIncarnationEndReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeactivateOutcome {
    pub node_id: NodeId,
    pub node_epoch: u64,
    pub incarnation_id: NodeIncarnationId,
    pub status: NodeIncarnationStatus,
    pub reason: NodeIncarnationEndReason,
    pub retired_worker_ids: Vec<WorkerId>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeHeartbeatRequest {
    pub incarnation_id: NodeIncarnationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeHeartbeatOutcome {
    pub node_id: NodeId,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AcquireRequest {
    pub node_id: NodeId,
    pub worker_id: WorkerId,
    pub incarnation_id: NodeIncarnationId,
    pub lease_ttl_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AcquireOutcome {
    Idle(AcquireIdle),
    NoCandidate(AcquireNoCandidate),
    Leased(LeaseDispatch),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcquireIdle {
    pub worker_id: WorkerId,
    pub scheduler_decision_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcquireNoCandidate {
    pub worker_id: WorkerId,
    pub scheduler_decision_id: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseDispatch {
    pub lease_id: LeaseId,
    pub scheduler_decision_id: u64,
    pub ticket_id: TicketId,
    pub worker_id: WorkerId,
    pub operation: String,
    pub dispatch_payload: JsonValue,
    pub lease_ttl_seconds: i64,
    pub heartbeat_after_seconds: i64,
    pub artifact_access_plan: ArtifactAccessPlan,
}

/// The dispatch plan's owner-local proof (ADR 0071). `owner_node_id` and
/// `access_evidence` are present together when the ticket declared byte work
/// and absent together otherwise; legacy mode/handle fields are rejected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactAccessPlan {
    pub id: u64,
    pub owner_node_id: Option<u64>,
    pub access_evidence: Option<voom_core::OwnerAccessEvidence>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseHeartbeatRequest {
    pub node_id: NodeId,
    pub worker_id: WorkerId,
    pub incarnation_id: NodeIncarnationId,
    pub lease_ttl_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseHeartbeatOutcome {
    pub lease_id: LeaseId,
    pub worker_id: WorkerId,
    pub ttl_seconds: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteRequest {
    pub node_id: NodeId,
    pub worker_id: WorkerId,
    pub incarnation_id: NodeIncarnationId,
    pub result: JsonValue,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteOutcome {
    pub lease_id: LeaseId,
    pub ticket_id: TicketId,
    pub worker_id: WorkerId,
    pub artifact_access_plan: ArtifactAccessPlan,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FailRequest {
    pub node_id: NodeId,
    pub worker_id: WorkerId,
    pub incarnation_id: NodeIncarnationId,
    pub reason: String,
    pub class: FailureClass,
    pub evidence: JsonValue,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailOutcome {
    pub lease_id: LeaseId,
    pub ticket_id: TicketId,
    pub worker_id: WorkerId,
    pub artifact_access_plan: ArtifactAccessPlan,
}

/// Request body for `POST /v1/artifact/commit/open` (ADR 0074).
#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitOpenRequest {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
}

/// The pinned expected facts of a commit intent (size + content hash).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitExpectedFacts {
    pub size_bytes: u64,
    pub content_hash: String,
}

/// One open commit intent from the listing for the caller's owned roots.
/// Never carries the fence.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenCommitIntent {
    pub id: ArtifactCommitIntentId,
    pub state: String,
    pub artifact_handle_id: ArtifactHandleId,
    pub staging_storage_root_id: StorageRootId,
    pub staging_provider_relative_locator: String,
    pub staging_location_epoch: u64,
    /// Where the staged bytes come from: the pinned source rooted address
    /// this agent materializes staging from during `applying` (ADR 0075).
    pub source_storage_root_id: StorageRootId,
    pub source_provider_relative_locator: String,
    pub target_storage_root_id: StorageRootId,
    pub target_provider_relative_locator: String,
    pub target_root_epoch: u64,
    pub intent_epoch: u64,
    pub expected_facts: CommitExpectedFacts,
    #[serde(default)]
    pub group: Option<voom_worker_protocol::OpenCommitGroupMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitOpenOutcome {
    pub intents: Vec<OpenCommitIntent>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitAuthorizeRequest {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
}

/// Mirror of the fenced authorization payload returned by
/// `POST /v1/artifact/commit/{intent_id}/authorize`.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitAuthorizeOutcome {
    pub intent_id: ArtifactCommitIntentId,
    pub commit_record_id: ArtifactCommitRecordId,
    pub staging_storage_root_id: StorageRootId,
    pub staging_provider_relative_locator: String,
    pub target_storage_root_id: StorageRootId,
    pub target_provider_relative_locator: String,
    /// The pinned source rooted address staging is materialized from.
    pub source_storage_root_id: StorageRootId,
    pub source_provider_relative_locator: String,
    pub expected_size_bytes: u64,
    pub expected_content_hash: String,
    /// Hex-encoded one-time 32-byte commit fence. Never logged or re-sent
    /// anywhere except the matching complete request.
    pub fence_hex: String,
}

impl std::fmt::Debug for CommitAuthorizeOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The one-time fence is capability material: never leak it through
        // a log or telemetry surface.
        f.debug_struct("CommitAuthorizeOutcome")
            .field("intent_id", &self.intent_id)
            .field("commit_record_id", &self.commit_record_id)
            .field("staging_storage_root_id", &self.staging_storage_root_id)
            .field(
                "staging_provider_relative_locator",
                &self.staging_provider_relative_locator,
            )
            .field("target_storage_root_id", &self.target_storage_root_id)
            .field(
                "target_provider_relative_locator",
                &self.target_provider_relative_locator,
            )
            .field("source_storage_root_id", &self.source_storage_root_id)
            .field(
                "source_provider_relative_locator",
                &self.source_provider_relative_locator,
            )
            .field("expected_size_bytes", &self.expected_size_bytes)
            .field("expected_content_hash", &self.expected_content_hash)
            .field("fence_hex", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitApplyingRequest {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitApplyingOutcome {
    pub intent_id: ArtifactCommitIntentId,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitOutcomeRequest {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
    pub evidence: CommitOutcomeEvidence,
}

/// Typed receipt evidence reported by the node (ADR 0074). The tag
/// discriminator rejects unknown variant names; each variant rejects unknown
/// fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommitOutcomeEvidence {
    Applied(CommitAppliedEvidence),
    Mismatched(CommitMismatchedEvidence),
    OutcomeUnknown(CommitOutcomeUnknownEvidence),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitObservedFacts {
    pub size_bytes: u64,
    pub content_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitAppliedEvidence {
    pub observed: CommitObservedFacts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitMismatchedEvidence {
    pub reason: String,
    pub observed: Option<CommitObservedFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitOutcomeUnknownEvidence {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitReceiptOutcome {
    pub intent_id: ArtifactCommitIntentId,
    pub kind: String,
}

#[derive(Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitCompleteRequest {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
    pub fence_hex: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitGroupCompleteRequest {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
    pub proof: voom_worker_protocol::CommitGroupProof,
}

impl std::fmt::Debug for CommitCompleteRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitCompleteRequest")
            .field("node_id", &self.node_id)
            .field("incarnation_id", &self.incarnation_id)
            .field("fence_hex", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitCompleteOutcome {
    pub intent_id: ArtifactCommitIntentId,
    pub commit_record_id: ArtifactCommitRecordId,
    pub result_file_version_id: Option<FileVersionId>,
    pub result_file_location_id: Option<FileLocationId>,
}

#[cfg(test)]
#[path = "client_test.rs"]
mod tests;
