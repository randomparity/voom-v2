//! Checks a program that scores quality (ADR 0189) as the node agent and the control plane do.

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;
use voom_core::LeaseId;
use voom_worker_protocol::{
    ClientHandle, HttpClient, NdjsonOutcome, NdjsonStream, OperationKind, OperationRequest,
    PictureChanges, ProgressFrame, ProtocolError, ScoreQualityRequest, ScoreQualityResult,
    ScorerResult, VerifyArtifactExpectedFacts, check_scores, file_observation::observe_file_facts,
};

use crate::manifest::{ActiveBinary, OperationCase};
use crate::{Harness, SuiteResult, WorkerLaunch};

const NAME: &str = "scorer";
/// For one check, which can score the files several times.
const CHECK_TIMEOUT: Duration = Duration::from_mins(10);
/// How long a program can send nothing while it works, unless the caller wants another limit.
pub const LONGEST_SILENCE: Duration = Duration::from_secs(30);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// A converted file and its original, which the program must be able to score.
#[derive(Debug, Clone)]
pub struct ScoredFiles {
    pub converted: PathBuf,
    pub original: PathBuf,
    pub changes: PictureChanges,
}

/// What the checks found, and the scores of the two files if there are any.
#[derive(Debug)]
pub struct ScorerReport {
    pub checks: SuiteResult,
    pub scores: Vec<ScorerResult>,
}

/// Starts the program and runs every check. It fails if it sends nothing for `longest_silence`.
///
/// # Errors
/// Returns why a file cannot be read or why the program did not start.
pub async fn run(
    harness: &Harness,
    files: &ScoredFiles,
    longest_silence: Duration,
) -> Result<ScorerReport, String> {
    let before = observe(files).await?;
    let launch = harness.launch().await.map_err(|error| error.to_string())?;
    let mut result = SuiteResult::default();
    if launch.scorers.is_empty() {
        result.fail("scorer::lists_scorers", "the start line has no scorers");
        return Ok(ScorerReport {
            checks: result,
            scores: Vec::new(),
        });
    }
    result.pass("scorer::lists_scorers");
    let wanted: Vec<_> = launch.scorers.iter().map(|s| s.name.clone()).collect();
    let request = ScoreQualityRequest {
        converted_path: text(&files.converted)?,
        converted_expected: before.0.clone(),
        original_path: text(&files.original)?,
        original_expected: before.1.clone(),
        scorers: wanted,
        changes: files.changes,
    };
    let entry = active_binary(&request);
    match within(crate::typed_suite::run_protocol(&launch, &entry)).await {
        Ok(checks) => result.extend(checks),
        Err(late) => result.fail("scorer::typed_suite", late),
    }
    let refusals = crate::raw_wire_suite::run_refusals(&launch, NAME, &entry.operations[0]);
    result.extend(refusals.await);

    let asker = Asker::new(&launch, longest_silence);
    asker
        .record(&mut result, "proves_its_identity", asker.proves_identity())
        .await;
    let scores = match within(asker.scores(&request))
        .await
        .and_then(|scores| scores)
    {
        Ok(scores) => {
            result.pass("scorer::scores_every_listed_scorer");
            scores
        }
        Err(problem) => {
            result.fail("scorer::scores_every_listed_scorer", problem);
            Vec::new()
        }
    };
    asker
        .record(
            &mut result,
            "works_once_for_one_key",
            asker.works_once(&request),
        )
        .await;
    if request.scorers.len() > 1 {
        asker
            .record(
                &mut result,
                "scores_one_scorer_alone",
                asker.scores_alone(&request),
            )
            .await;
    }
    asker
        .record(
            &mut result,
            "refuses_an_empty_request",
            asker.refuses(json!({})),
        )
        .await;
    asker
        .record(
            &mut result,
            "refuses_unlisted_scorer",
            asker.refuses_unlisted(&request),
        )
        .await;
    asker
        .record(
            &mut result,
            "reports_a_missing_file",
            asker.reports_missing(&request),
        )
        .await;
    asker
        .record(&mut result, "still_scores_after_a_failure", async {
            asker.scores(&request).await.map(|_| ())
        })
        .await;
    if observe(files).await? == before {
        result.pass("scorer::leaves_the_files_alone");
    } else {
        result.fail("scorer::leaves_the_files_alone", "a file has changed");
    }
    end(&mut result, launch).await;
    Ok(ScorerReport {
        checks: result,
        scores,
    })
}

/// The agent closes stdin to end a worker.
async fn end(result: &mut SuiteResult, launch: WorkerLaunch) {
    let name = "scorer::ends_when_stdin_closes";
    match launch.shutdown(SHUTDOWN_GRACE).await {
        Ok(status) if status.success() => result.pass(name),
        Ok(status) => result.fail(
            name,
            format!(
                "ended with {status}; it is killed after {} s",
                SHUTDOWN_GRACE.as_secs()
            ),
        ),
        Err(error) => result.fail(name, error.to_string()),
    }
}

fn active_binary(request: &ScoreQualityRequest) -> ActiveBinary {
    ActiveBinary {
        name: NAME.to_owned(),
        target: NAME.to_owned(),
        status: "active".to_owned(),
        required: true,
        operations: vec![OperationCase {
            operation: OperationKind::ScoreQuality,
            valid_payload: json!(request),
            invalid_payload: json!({}),
        }],
        path: None,
    }
}

async fn observe(
    files: &ScoredFiles,
) -> Result<(VerifyArtifactExpectedFacts, VerifyArtifactExpectedFacts), String> {
    let facts = async |path: &PathBuf| {
        let seen = observe_file_facts(path)
            .await
            .map_err(|error| format!("{}: {error:?}", path.display()))?;
        Ok::<_, String>(VerifyArtifactExpectedFacts {
            size_bytes: seen.size_bytes,
            content_hash: seen.content_hash,
            modified_at: None,
            local_file_key: None,
        })
    };
    Ok((
        facts(&files.converted).await?,
        facts(&files.original).await?,
    ))
}

fn text(path: &std::path::Path) -> Result<String, String> {
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not UTF-8", path.display()))
}

async fn within<T>(check: impl Future<Output = T>) -> Result<T, String> {
    tokio::time::timeout(CHECK_TIMEOUT, check)
        .await
        .map_err(|_| format!("no end after {} minutes", CHECK_TIMEOUT.as_secs() / 60))
}

/// Sends requests as the node agent does.
struct Asker<'a> {
    client: HttpClient,
    launch: &'a WorkerLaunch,
    sent: std::cell::Cell<u64>,
    longest_silence: Duration,
}

impl<'a> Asker<'a> {
    fn new(launch: &'a WorkerLaunch, longest_silence: Duration) -> Self {
        Self {
            client: HttpClient::new(launch.bound),
            launch,
            sent: std::cell::Cell::new(100),
            longest_silence,
        }
    }

    async fn record(
        &self,
        result: &mut SuiteResult,
        name: &str,
        check: impl Future<Output = Result<(), String>>,
    ) {
        match within(check).await.and_then(|checked| checked) {
            Ok(()) => result.pass(format!("{NAME}::{name}")),
            Err(problem) => result.fail(format!("{NAME}::{name}"), problem),
        }
    }

    /// The node agent starts no work on a worker that cannot do this.
    async fn proves_identity(&self) -> Result<(), String> {
        self.client
            .identity(&self.launch.credentials)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn operation(&self, payload: serde_json::Value) -> (String, OperationRequest) {
        let lease = self.sent.get();
        self.sent.set(lease + 1);
        let operation = OperationRequest {
            operation: OperationKind::ScoreQuality,
            lease_id: LeaseId(lease),
            payload,
            heartbeat_deadline_ms: 60_000,
            progress_idle_deadline_ms: u32::try_from(self.longest_silence.as_millis())
                .unwrap_or(u32::MAX),
        };
        (format!("scorer-{lease}"), operation)
    }

    async fn ask(&self, payload: serde_json::Value) -> Result<ProgressFrame, ProtocolError> {
        let (key, operation) = self.operation(payload);
        let credentials = &self.launch.credentials;
        let mut stream = self.client.dispatch(credentials, &key, operation).await?;
        self.last_frame(&mut stream.frames).await
    }

    async fn last_frame(&self, frames: &mut NdjsonStream) -> Result<ProgressFrame, ProtocolError> {
        loop {
            let next = tokio::time::timeout(self.longest_silence, frames.next_frame());
            let next = next.await.map_err(|_| ProtocolError::MalformedFrame {
                detail: format!("nothing was sent for {:?}", self.longest_silence),
            })?;
            match next? {
                NdjsonOutcome::Frame(_) => {}
                NdjsonOutcome::Terminated(frame) => return Ok(frame),
                NdjsonOutcome::StreamEnd => {
                    return Err(ProtocolError::MalformedFrame {
                        detail: "the answer ended without a result or an error".to_owned(),
                    });
                }
            }
        }
    }

    async fn result(&self, request: &ScoreQualityRequest) -> Result<ScoreQualityResult, String> {
        match self
            .ask(json!(request))
            .await
            .map_err(|error| error.to_string())?
        {
            ProgressFrame::Result { payload, .. } => {
                let result = serde_json::from_value(payload)
                    .map_err(|error| format!("the result cannot be read: {error}"))?;
                check_scores(&result, &request.scorers, &self.launch.scorers)?;
                Ok(result)
            }
            ProgressFrame::Error { message, .. } => Err(format!("it reported: {message}")),
            frame => Err(format!("unexpected message {frame:?}")),
        }
    }

    async fn scores(&self, request: &ScoreQualityRequest) -> Result<Vec<ScorerResult>, String> {
        let result = self.result(request).await?;
        match result.not_scored.first() {
            None => Ok(result.scores),
            Some(failure) => Err(format!("{}: {}", failure.scorer, failure.reason)),
        }
    }

    /// The same request again, while the first one runs, must not start the work a second time.
    async fn works_once(&self, request: &ScoreQualityRequest) -> Result<(), String> {
        let (key, operation) = self.operation(json!(request));
        let credentials = &self.launch.credentials;
        let first = self.client.dispatch(credentials, &key, operation.clone());
        let mut first = first.await.map_err(|error| error.to_string())?;
        let second = self.client.dispatch(credentials, &key, operation).await;
        let answer = self.last_frame(&mut first.frames).await;
        let answer = answer.map_err(|error| error.to_string())?;
        match second {
            Err(ProtocolError::DuplicateIdempotencyKey { .. }) => Ok(()),
            Err(error) => Err(format!("the second request got: {error}")),
            // The first one was finished already, so its answer comes again.
            Ok(mut second) => match self.last_frame(&mut second.frames).await {
                Ok(again) if again == answer => Ok(()),
                _ => Err("the same request started the work twice".to_owned()),
            },
        }
    }

    async fn scores_alone(&self, request: &ScoreQualityRequest) -> Result<(), String> {
        for scorer in &request.scorers {
            let alone = ScoreQualityRequest {
                scorers: vec![scorer.clone()],
                ..request.clone()
            };
            self.scores(&alone).await?;
        }
        Ok(())
    }

    async fn refuses_unlisted(&self, request: &ScoreQualityRequest) -> Result<(), String> {
        let unlisted = ScoreQualityRequest {
            scorers: vec!["voom.unlisted".to_owned()],
            ..request.clone()
        };
        self.refuses(json!(unlisted)).await
    }

    /// A refusal can come before or after the work was accepted.
    async fn refuses(&self, payload: serde_json::Value) -> Result<(), String> {
        match self.ask(payload).await {
            Err(ProtocolError::InvalidPayload { .. }) | Ok(ProgressFrame::Error { .. }) => Ok(()),
            other => Err(format!("expected a refusal, got {other:?}")),
        }
    }

    /// Either way is right: an error for the whole request, or a reason for each scorer.
    async fn reports_missing(&self, request: &ScoreQualityRequest) -> Result<(), String> {
        let missing = ScoreQualityRequest {
            converted_path: format!("{}.missing", request.converted_path),
            ..request.clone()
        };
        match self.ask(json!(missing)).await {
            Err(ProtocolError::InvalidPayload { .. }) | Ok(ProgressFrame::Error { .. }) => Ok(()),
            Ok(ProgressFrame::Result { payload, .. }) => {
                let result: ScoreQualityResult = serde_json::from_value(payload)
                    .map_err(|error| format!("the result cannot be read: {error}"))?;
                check_scores(&result, &missing.scorers, &self.launch.scorers)?;
                if result.scores.is_empty() {
                    Ok(())
                } else {
                    Err("a file that does not exist got scores".to_owned())
                }
            }
            other => Err(format!("expected an error, got {other:?}")),
        }
    }
}
