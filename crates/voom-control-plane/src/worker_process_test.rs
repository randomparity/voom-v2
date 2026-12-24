use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, ReadBuf};
use voom_core::LeaseId;
use voom_worker_protocol::{DispatchStream, NdjsonReader, OperationResponse};

use super::{
    NoopWorkerProgressHandler, WorkerStreamError, WorkerStreamLabels, consume_worker_stream,
};

/// The connection of a worker that was killed.
struct Reset;

impl AsyncRead for Reset {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
    }
}

#[tokio::test]
async fn a_lost_connection_ends_the_stream_and_breaks_no_protocol() {
    let reader: Pin<Box<dyn AsyncRead + Send + Unpin>> = Box::pin(Reset);
    let stream = DispatchStream {
        response: OperationResponse {
            lease_id: LeaseId(1),
            accepted_at: time::OffsetDateTime::UNIX_EPOCH,
        },
        frames: NdjsonReader::new(reader, LeaseId(1)),
    };
    let labels = WorkerStreamLabels {
        progress_idle_timeout: "idle",
        stream_protocol: "stream failed",
        terminal_frame_as_progress: "terminal as progress",
        progress_terminal: "progress as terminal",
        stream_ended: "ended",
        result_decode: "decode",
    };

    let error = consume_worker_stream::<serde_json::Value, _>(
        stream,
        Duration::from_secs(5),
        labels,
        &mut NoopWorkerProgressHandler,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(&error, WorkerStreamError::StreamEnded { message }
            if message.starts_with("stream failed")),
        "{error:?}"
    );
}
