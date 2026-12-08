use voom_ffprobe_worker::{FfprobeConfig, operation_handler};
use voom_worker_protocol::{WorkerStartupError, run_worker_main};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), WorkerStartupError> {
    run_worker_main(|| {
        let config = FfprobeConfig::from_process_env().map_err(WorkerStartupError::dependency)?;
        Ok(operation_handler(config))
    })
    .await
}
