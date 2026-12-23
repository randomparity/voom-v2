//! Shared `main` bootstrap for worker binaries: environment startup, the
//! `BOUND addr=...` readiness line, and the stdin-EOF shutdown watchdog.

#![expect(
    clippy::print_stdout,
    reason = "workers advertise readiness with BOUND addr=... on stdout"
)]

use std::io::Read;

use tokio::sync::oneshot;

use crate::{
    HttpServer, OperationHandler, ServerRunning, WorkerStartupError,
    load_worker_bind_addr_from_env, load_worker_credentials_from_env, serve_worker_http,
};

/// Runs a worker to completion: loads credentials and the bind address from
/// the environment, builds the operation handler, serves HTTP, prints the
/// `BOUND` line, and shuts down when stdin reaches EOF.
///
/// # Errors
///
/// Returns the startup error from environment loading, `build_handler`, or
/// binding the server.
pub async fn run_worker_main(
    build_handler: impl FnOnce() -> Result<OperationHandler, WorkerStartupError>,
) -> Result<(), WorkerStartupError> {
    let credentials = load_worker_credentials_from_env()?;
    let bind = load_worker_bind_addr_from_env()?;
    let server = HttpServer::new(credentials, build_handler()?);
    let running = serve_worker_http(&server, bind).await?;

    println!("BOUND addr={}", running.bound);

    wait_for_stdin_eof_and_shutdown(running).await;
    Ok(())
}

/// Blocks until stdin reaches EOF (or errors), signals server shutdown, and
/// waits for the server task to finish.
pub async fn wait_for_stdin_eof_and_shutdown(running: ServerRunning) {
    let ServerRunning {
        shutdown, joined, ..
    } = running;
    let watchdog = std::thread::spawn(move || {
        shutdown_at_reader_end(std::io::stdin().lock(), shutdown);
    });
    let _ = watchdog.join();
    let _ = joined.await;
}

fn shutdown_at_reader_end(mut reader: impl Read, shutdown: oneshot::Sender<()>) {
    let mut buffer = [0_u8; 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    let _ = shutdown.send(());
}

#[cfg(test)]
#[path = "bootstrap_test.rs"]
mod tests;
