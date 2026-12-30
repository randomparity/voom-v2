use std::path::Path;

use tempfile::TempDir;
use voom_core::{ErrorCode, FailureClass, LeaseId};
use voom_worker_protocol::http::OperationBody;

use super::*;
use voom_worker_protocol::{
    ClientHandle, HttpClient, HttpServer, NdjsonOutcome, ScanCandidate, ScanCandidateFile,
    ServerHandle, WorkerCredentials, decode_candidate_progress,
};

fn operation_request(operation: OperationKind, payload: serde_json::Value) -> OperationRequest {
    OperationRequest {
        operation,
        lease_id: LeaseId(42),
        payload,
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    }
}

fn scan_request_payload(provider_locator: &str) -> serde_json::Value {
    serde_json::to_value(ScanLibraryRequest {
        membership: None,
        scope: voom_core::ScanScope::Full,
        provider_locator: provider_locator.to_owned(),
        extension_allowlist: Vec::new(),
        patterns: voom_core::ScanPatterns::default(),
    })
    .unwrap_or(serde_json::Value::Null)
}

fn buffered_body(dispatch: &OperationDispatch) -> Option<&[u8]> {
    match &dispatch.body {
        OperationBody::Buffered(bytes) => Some(bytes),
        OperationBody::Streaming(_) => None,
    }
}

fn parse_frames(body: &[u8]) -> Option<Vec<ProgressFrame>> {
    let mut frames = Vec::new();
    for line in body.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice(line) {
            Ok(frame) => frames.push(frame),
            Err(_) => return None,
        }
    }
    Some(frames)
}

#[tokio::test]
async fn non_scan_library_operations_are_protocol_errors() {
    let request = operation_request(OperationKind::HashFile, serde_json::Value::Null);
    let result = handle_operation(request).await;
    assert!(
        matches!(&result, Err(ProtocolError::UnknownOperation { name }) if name == "HashFile"),
        "expected UnknownOperation('HashFile'), got {result:?}"
    );
}

#[tokio::test]
async fn malformed_payload_is_a_terminal_malformed_worker_result_frame_on_http_200() {
    // A malformed payload must be a terminal worker result on HTTP 200 so
    // retries replay it instead of evicting the idempotency row.
    let request = operation_request(
        OperationKind::ScanLibrary,
        serde_json::json!({ "provider_locator": 12 }),
    );
    let dispatched = handle_operation(request).await;
    assert!(dispatched.is_ok(), "expected dispatch, got {dispatched:?}");
    let Ok(dispatch) = dispatched else {
        return;
    };
    let body = buffered_body(&dispatch);
    assert!(
        body.is_some(),
        "malformed-payload path must buffer its body"
    );
    let frames = parse_frames(body.unwrap_or_default());
    assert!(frames.is_some(), "body did not parse as NDJSON frames");
    assert!(
        matches!(
            frames.as_deref(),
            Some([ProgressFrame::Error {
                lease_id: LeaseId(42),
                class: FailureClass::MalformedWorkerResult,
                code: ErrorCode::MalformedWorkerResult,
                ..
            }])
        ),
        "unexpected frames: {frames:?}"
    );
}

/// The frames of one dispatch over HTTP, none of them later than the agent would wait.
async fn frames_in_time(
    handler: OperationHandler,
    request: OperationRequest,
) -> Vec<ProgressFrame> {
    let idle = Duration::from_millis(request.progress_idle_deadline_ms.into());
    frames_of(handler, request, idle).await
}

/// The frames of one dispatch over HTTP, none of them later than `idle` after the one before.
async fn frames_of(
    handler: OperationHandler,
    request: OperationRequest,
    idle: Duration,
) -> Vec<ProgressFrame> {
    let credentials = WorkerCredentials {
        worker_id: voom_core::WorkerId(7),
        worker_epoch: 3,
        secret: secrecy::SecretString::from("test-secret"),
    };
    let server = HttpServer::new(credentials.clone(), handler)
        .serve(([127, 0, 0, 1], 0).into())
        .await
        .unwrap();
    let client = HttpClient::new(server.bound);
    let mut dispatch = tokio::time::timeout(idle, client.dispatch(&credentials, "scan", request))
        .await
        .unwrap()
        .unwrap();
    let mut frames = Vec::new();
    loop {
        let next = tokio::time::timeout(idle, dispatch.frames.next_frame());
        match next.await.unwrap().unwrap() {
            NdjsonOutcome::Frame(frame) => frames.push(frame),
            NdjsonOutcome::Terminated(frame) => {
                frames.push(frame);
                break;
            }
            NdjsonOutcome::StreamEnd => unreachable!("no terminal frame"),
        }
    }
    let numbers: Vec<_> = frames.iter().map(ProgressFrame::seq).collect();
    assert_eq!(numbers, (0..frames.len() as u64).collect::<Vec<_>>());
    frames
}

/// A walk of `root` that takes 2.2 seconds. It comes to an entry every 100 ms, but only in the first
/// `moving` milliseconds.
fn slow_walk(root: std::path::PathBuf, moving: u64) -> OperationHandler {
    Arc::new(move |request| {
        let root = root.clone();
        Box::pin(async move {
            let progress = Arc::new(AtomicU64::new(0));
            Ok(stream_operation(
                request.lease_id,
                OffsetDateTime::now_utc(),
                request.progress_idle_deadline_ms,
                Arc::clone(&progress),
                false,
                tokio::sync::mpsc::channel(1).1,
                async move {
                    for elapsed in (0..2_200).step_by(100) {
                        if elapsed < moving {
                            progress.fetch_add(1, Ordering::Relaxed);
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Ok(scan_root(&root, &[], &progress).unwrap())
                },
            ))
        })
    })
}

#[tokio::test]
async fn inventory_streams_primaries_and_targeted_verification_groups_sidecars() {
    let dir = TempDir::new().unwrap();
    seed_media(dir.path());
    let mut payload = scan_request_payload(dir.path().to_str().unwrap());
    for (scope, count) in [
        (serde_json::json!("inventory"), 2),
        (serde_json::json!({"verify":"movie/movie.mkv"}), 1),
    ] {
        payload["scope"] = scope;
        let request = operation_request(OperationKind::ScanLibrary, payload.clone());
        let frames = frames_in_time(operation_handler(), request).await;
        let Some(ProgressFrame::Result {
            payload: result, ..
        }) = frames.last()
        else {
            unreachable!("no successful terminal result")
        };
        assert_eq!(result["discovered_count"], count);
        if count == 2 {
            assert_eq!(
                result["inventory_group_count"], 1,
                "membership must follow streamed primaries"
            );
        }
        let mut candidates = Vec::new();
        for frame in &frames {
            if let ProgressFrame::Progress {
                payload: Some(value),
                ..
            } = frame
            {
                candidates.extend(decode_candidate_progress(value).unwrap());
            }
        }
        if count == 2 {
            assert_eq!(candidates.len(), 3);
            payload["membership"] = serde_json::to_value(&candidates[2]).unwrap();
            assert!(candidates[..2].iter().all(|c| c.sidecars.is_empty()));
            assert_eq!(
                candidates[2].sidecars[0].provider_relative_locator,
                "movie/movie.srt"
            );
        } else {
            assert_eq!(candidates.len(), 1);
            assert_eq!(
                candidates[0].primary.provider_relative_locator,
                "movie/movie.mkv"
            );
            assert_eq!(
                candidates[0].sidecars[0].provider_relative_locator,
                "movie/movie.srt"
            );
        }
    }
}

#[tokio::test]
async fn a_walk_that_hangs_does_not_report() {
    let dir = TempDir::new().unwrap();
    let handler = slow_walk(dir.path().to_owned(), 1);

    let request = operation_request(OperationKind::ScanLibrary, serde_json::json!({}));
    let frames = frames_of(handler, request, Duration::from_secs(5)).await;

    // One report for the entry before the walk hung, and the result.
    assert_eq!(frames.len(), 2, "{frames:?}");
}

#[tokio::test]
async fn a_long_walk_reports_until_it_is_done() {
    let dir = TempDir::new().unwrap();
    seed_media(dir.path());
    let handler = slow_walk(dir.path().to_owned(), 2_200);

    let request = operation_request(OperationKind::ScanLibrary, serde_json::json!({}));
    let frames = frames_in_time(handler, request).await;

    let candidates: Vec<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            ProgressFrame::Progress { payload, .. } => Some(
                decode_candidate_progress(payload.as_ref().unwrap())
                    .unwrap()
                    .len(),
            ),
            _ => None,
        })
        .collect();
    let (found, waiting) = candidates.split_last().unwrap();
    assert_eq!(*found, 2);
    assert!(
        waiting.len() >= 3 && waiting.iter().all(|count| *count == 0),
        "{candidates:?}"
    );
    assert!(matches!(frames.last(), Some(ProgressFrame::Result { .. })));
}

#[tokio::test]
async fn unavailable_root_yields_a_terminal_artifact_unavailable_error_frame() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("does-not-exist");
    let request = operation_request(
        OperationKind::ScanLibrary,
        scan_request_payload(missing.to_string_lossy().as_ref()),
    );

    let frames = frames_in_time(operation_handler(), request).await;

    assert!(
        matches!(
            frames.as_slice(),
            [ProgressFrame::Error {
                lease_id: LeaseId(42),
                class: FailureClass::ArtifactUnavailable,
                ..
            }]
        ),
        "unexpected frames: {frames:?}"
    );
}

#[test]
fn frames_carry_decodable_candidates_then_the_result_counts() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    seed_media(dir.path());

    let walked = scan_root(dir.path(), &[], &AtomicU64::new(0));
    assert!(walked.is_ok(), "walk failed: {:?}", walked.as_ref().err());
    let Some(mut outcome) = walked.ok() else {
        return;
    };

    let locked = voom_core::ProviderRelativeLocator::new("locked".to_owned()).unwrap();
    outcome.unread.push(locked);
    let built = build_frames(LeaseId(42), 0, &outcome, None);
    assert!(built.is_ok(), "frame build failed");
    let Some(frames) = built.ok() else {
        return;
    };
    assert!(frames.len() >= 2, "expected progress + result frames");

    // Every progress payload must survive the strict structural decode the
    // agent will apply.
    for frame in &frames[..frames.len() - 1] {
        match frame {
            ProgressFrame::Progress {
                seq,
                payload: Some(payload),
                ..
            } => {
                let decoded = decode_candidate_progress(payload);
                assert!(decoded.is_ok(), "progress payload rejected: {decoded:?}");
                assert_eq!(*seq, 0);
            }
            other => assert_progress_frame(other),
        }
    }

    match &frames[frames.len() - 1] {
        ProgressFrame::Result { seq, payload, .. } => {
            let expected = serde_json::json!({
                "discovered_count": 2,
                "skipped_count": 0,
                "unread": ["locked"],
            });
            assert_eq!(payload, &expected);
            assert_eq!(*seq, u64::try_from(frames.len() - 1).unwrap_or(u64::MAX));
        }
        other => assert_progress_frame(other),
    }
}

fn assert_progress_frame(frame: &ProgressFrame) {
    assert!(
        matches!(frame, ProgressFrame::Progress { .. }),
        "unexpected terminal/other frame: {frame:?}"
    );
}

fn seed_media(dir: &Path) {
    for relative in ["movie/movie.mkv", "movie/movie.srt", "shorts/clip.mp4"] {
        let target = dir.join(relative);
        if let Some(parent) = target.parent() {
            assert!(std::fs::create_dir_all(parent).is_ok());
        }
        assert!(std::fs::write(target, b"x").is_ok());
    }
}

#[test]
fn empty_enumeration_terminates_with_only_a_zero_result_frame() {
    let Ok(dir) = TempDir::new() else {
        return;
    };

    let walked = scan_root(dir.path(), &[], &AtomicU64::new(0));
    assert!(walked.is_ok(), "walk failed: {:?}", walked.as_ref().err());
    let Some(outcome) = walked.ok() else {
        return;
    };

    let built = build_frames(LeaseId(42), 0, &outcome, None);
    let Some(frames) = built.ok() else {
        return;
    };

    assert_eq!(frames.len(), 1);
    assert!(
        matches!(
            frames.first(),
            Some(ProgressFrame::Result { payload, .. })
                if *payload == serde_json::json!({"discovered_count": 0, "skipped_count": 0})
        ),
        "unexpected frames: {frames:?}"
    );
}

fn synthetic_candidate(index: usize) -> ScanCandidate {
    ScanCandidate {
        primary: ScanCandidateFile {
            provider_relative_locator: format!("dir-{index}/movie-{index}.mkv"),
            provider_object_identity: format!("dev={index};ino={index};pad={}", "x".repeat(160)),
            size_bytes: u64::try_from(index).unwrap_or_default(),
            modified_at: "2026-01-01T00:00:00Z".to_owned(),
            kind: None,
        },
        sidecars: vec![ScanCandidateFile {
            provider_relative_locator: format!("dir-{index}/movie-{index}.srt"),
            provider_object_identity: format!("dev={index};ino={index};pad={}", "y".repeat(160)),
            size_bytes: u64::try_from(index).unwrap_or_default(),
            modified_at: "2026-01-01T00:00:00Z".to_owned(),
            kind: Some("external_subtitle".to_owned()),
        }],
    }
}

#[test]
fn batching_respects_both_candidate_and_byte_bounds() {
    // 300 two-file candidates (~75 KiB serialized) force splits on both the
    // 256-candidate bound and the 32 KiB byte budget.
    let candidates: Vec<ScanCandidate> = (0..300).map(synthetic_candidate).collect();

    let batched = batch_candidate_payloads(&candidates);
    assert!(
        batched.is_ok(),
        "batching failed: {:?}",
        batched.as_ref().err()
    );
    let Some(payloads) = batched.ok() else {
        return;
    };

    assert!(
        payloads.len() >= 3,
        "expected multiple batches, got {}",
        payloads.len()
    );
    let mut total = 0_usize;
    for payload in &payloads {
        let decoded = decode_candidate_progress(payload);
        assert!(
            decoded.is_ok(),
            "batch payload rejected by decode: {decoded:?}"
        );
        let Some(batch) = decoded.ok() else {
            return;
        };
        total += batch.len();
        assert!(batch.len() <= MAX_PROGRESS_CANDIDATES);
        let serialized = serde_json::to_vec(payload);
        assert!(serialized.is_ok(), "re-serialization failed");
        if let Ok(bytes) = serialized {
            assert!(bytes.len() <= MAX_PROGRESS_PAYLOAD_BYTES);
        }
    }
    assert_eq!(
        total,
        candidates.len(),
        "batching lost or duplicated candidates"
    );
}

#[test]
fn single_candidate_over_the_byte_budget_is_a_malformed_worker_result() {
    let mut oversized = synthetic_candidate(0);
    oversized.primary.provider_object_identity = format!(
        "dev=1;ino=1;pad={}",
        "x".repeat(MAX_PROGRESS_PAYLOAD_BYTES + 1)
    );

    let batched = batch_candidate_payloads(std::slice::from_ref(&oversized));
    assert!(
        matches!(&batched, Err(ScanWorkerError::MalformedWorkerResult { .. })),
        "expected MalformedWorkerResult, got {batched:?}"
    );
}

#[tokio::test]
async fn inventory_reassigns_the_cross_directory_tie_only_at_the_next_walk() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for folder in ["A", "B", "C", "D"] {
        std::fs::create_dir(root.join(folder)).unwrap();
    }
    let mut payload = scan_request_payload(root.to_str().unwrap());
    payload["scope"] = serde_json::json!("inventory");
    for (primaries, added, winner) in [
        (0, vec![], None),
        (
            2,
            vec!["A/movie.mkv", "B/movie.en.srt", "D/movie.mkv"],
            Some("A/movie.mkv"),
        ),
        (3, vec!["C/movie.en.mkv"], Some("C/movie.en.mkv")),
    ] {
        for file in added {
            std::fs::write(root.join(file), b"dummy").unwrap();
        }
        let request = operation_request(OperationKind::ScanLibrary, payload.clone());
        let frames = frames_in_time(operation_handler(), request).await;
        let Some(ProgressFrame::Result {
            payload: result, ..
        }) = frames.last()
        else {
            unreachable!()
        };
        assert_eq!(result["discovered_count"], primaries);
        assert_eq!(result["inventory_group_count"], u64::from(winner.is_some()));
        let mut grouped = Vec::new();
        for frame in &frames {
            if let ProgressFrame::Progress {
                payload: Some(value),
                ..
            } = frame
            {
                for candidate in decode_candidate_progress(value).unwrap() {
                    if !candidate.sidecars.is_empty() {
                        assert_eq!(candidate.sidecars.len(), 1);
                        assert_eq!(
                            candidate.sidecars[0].provider_relative_locator,
                            "B/movie.en.srt"
                        );
                        grouped.push(candidate.primary.provider_relative_locator);
                    }
                }
            }
        }
        assert_eq!(grouped, winner.into_iter().collect::<Vec<_>>());
    }
}

#[tokio::test]
async fn direct_verification_checks_saved_members_and_current_policy() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = TempDir::new().unwrap();
    for file in [
        "A/movie.mkv",
        "A/movie.en.srt",
        "B/movie.en.mkv",
        "C/movie.ogg",
    ] {
        let path = root.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"data").unwrap();
    }
    let mut payload = scan_request_payload(root.path().to_str().unwrap());
    payload["scope"] = serde_json::json!("inventory");
    let frames = frames_in_time(
        operation_handler(),
        operation_request(OperationKind::ScanLibrary, payload.clone()),
    )
    .await;
    let group = frames
        .iter()
        .filter_map(|f| match f {
            ProgressFrame::Progress {
                payload: Some(value),
                ..
            } => Some(decode_candidate_progress(value).unwrap()),
            _ => None,
        })
        .flatten()
        .find(|c| !c.sidecars.is_empty())
        .unwrap();
    assert_eq!(group.primary.provider_relative_locator, "A/movie.mkv");
    assert_eq!(group.sidecars.len(), 2);
    assert_eq!(group.sidecars[1].kind.as_deref(), Some("external_audio"));
    let run = |p| async move {
        let frames = frames_in_time(
            operation_handler(),
            operation_request(OperationKind::ScanLibrary, p),
        )
        .await;
        matches!(frames.last(), Some(ProgressFrame::Result { .. }))
    };
    payload["scope"] = serde_json::json!({"verify":"A/movie.mkv"});
    assert!(!run(payload.clone()).await);
    payload["membership"] = serde_json::json!(group);
    assert!(run(payload.clone()).await);
    for excluded in ["A", "C", "C/movie.ogg"] {
        let mut blocked = payload.clone();
        blocked["patterns"] = serde_json::json!({"exclude":[excluded],"include":[]});
        assert!(!run(blocked).await, "{excluded}");
    }
    let mut audio = payload.clone();
    audio["extension_allowlist"] = serde_json::json!(["mkv", "ogg"]);
    assert!(!run(audio).await);
    let sidecar = root.path().join("C/movie.ogg");
    std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&sidecar).is_err() {
        assert!(!run(payload.clone()).await);
    }
    std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::rename(root.path().join("C"), root.path().join("renamed")).unwrap();
    symlink("renamed", root.path().join("C")).unwrap();
    assert!(!run(payload.clone()).await);
    std::fs::remove_file(root.path().join("C")).unwrap();
    std::fs::rename(root.path().join("renamed"), root.path().join("C")).unwrap();
    std::fs::write(sidecar, b"changed").unwrap();
    assert!(!run(payload).await);
}
