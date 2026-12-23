use voom_verify_artifact_worker::operation_handler;
use voom_worker_protocol::{WorkerStartupError, run_worker_main};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), WorkerStartupError> {
    run_worker_main(|| Ok(operation_handler())).await
}
