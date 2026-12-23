use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Mutex;
use voom_worker_protocol::ToolRunEnd;

use super::*;

/// Fails the first `outages` requests, and refuses every batch that holds a `bad` report.
#[derive(Debug, Default)]
struct Receiver {
    outages: usize,
    requests: AtomicUsize,
    keys: Mutex<Vec<String>>,
    batches: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl ToolRunReceiver for Receiver {
    async fn record_tool_runs(
        &self,
        request: &RetryRequest<ToolRunBatch>,
    ) -> Result<ToolRunBatchOutcome, VoomError> {
        self.keys
            .lock()
            .await
            .push(request.idempotency_key().to_owned());
        if self.requests.fetch_add(1, Ordering::SeqCst) < self.outages {
            return Err(VoomError::ExternalSystemUnavailable("down".to_owned()));
        }
        let batch: ToolRunBatch = serde_json::from_slice(request.body()).unwrap();
        let ids: Vec<_> = batch
            .runs
            .iter()
            .map(|run| run.report.run_id().to_owned())
            .collect();
        if ids.iter().any(|id| id == "bad") {
            return Err(VoomError::Conflict("not yours".to_owned()));
        }
        let recorded = ids.len();
        self.batches.lock().await.push(ids);
        Ok(ToolRunBatchOutcome { recorded })
    }
}

fn report(run_id: &str) -> ToolRunReport {
    ToolRunReport::Ended(ToolRunEnd {
        run_id: run_id.to_owned(),
        duration_ms: 1,
        exit_code: Some(0),
        signal: None,
        failure: None,
        log_tail: String::new(),
    })
}

fn queue(receiver: Receiver) -> (Arc<Receiver>, ToolRunQueue, ToolRunScope) {
    let receiver = Arc::new(receiver);
    let queue = ToolRunQueue::start(receiver.clone(), NodeId(7));
    let scope = queue.clone().scope(WorkerId(3), Some(LeaseId(5)));
    (receiver, queue, scope)
}

#[tokio::test(start_paused = true)]
async fn reports_wait_out_an_outage_and_arrive_once_in_order() {
    let (receiver, queue, scope) = queue(Receiver {
        outages: 3,
        ..Receiver::default()
    });
    let ids: Vec<_> = (0..BATCH_REPORTS + 3).map(|n| n.to_string()).collect();
    for id in &ids {
        scope.report(report(id));
    }

    queue.flush(Duration::from_mins(1)).await;

    let batches = receiver.batches.lock().await;
    assert_eq!(batches.concat(), ids);
    assert!(batches.iter().all(|batch| batch.len() <= BATCH_REPORTS));
    let keys = receiver.keys.lock().await;
    assert!(keys[..4].iter().all(|key| *key == keys[0]), "{keys:?}");
}

#[tokio::test(start_paused = true)]
async fn a_refused_report_does_not_take_the_others_with_it() {
    let (receiver, queue, scope) = queue(Receiver::default());
    for id in ["one", "bad", "two"] {
        scope.report(report(id));
    }

    queue.flush(Duration::from_mins(1)).await;

    assert_eq!(receiver.batches.lock().await.concat(), ["one", "two"]);
}

#[tokio::test(start_paused = true)]
async fn a_flush_ends_at_its_limit_and_the_reports_still_arrive() {
    let (receiver, queue, scope) = queue(Receiver {
        outages: 3,
        ..Receiver::default()
    });
    scope.report(report("one"));

    queue.flush(Duration::from_secs(1)).await;
    assert!(receiver.batches.lock().await.is_empty());

    queue.flush(Duration::from_mins(1)).await;
    assert_eq!(receiver.batches.lock().await.concat(), ["one"]);
}
