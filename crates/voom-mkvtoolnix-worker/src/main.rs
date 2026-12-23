use voom_mkvtoolnix_worker::{operation_handler, preflight_from_process_env};
use voom_worker_protocol::{WorkerStartupError, run_worker_main};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), WorkerStartupError> {
    run_worker_main(|| {
        let config = preflight_from_process_env().map_err(WorkerStartupError::dependency)?;
        Ok(operation_handler(config))
    })
    .await
}
