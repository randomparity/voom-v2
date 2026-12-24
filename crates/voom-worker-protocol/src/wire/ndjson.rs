//! NDJSON progress-stream codec. Phase 1 design §3.5.
//!
//! `NdjsonReader` and `NdjsonWriter` enforce the framing invariants
//! the rest of Sprint 2 relies on:
//!
//! - Every frame carries a monotonic `seq` starting at 0. Frames with
//!   `seq ≤ last_seq` are dropped; frames with `seq > last_seq + 1`
//!   abort the stream with `OutOfOrderFrame`.
//! - Every frame is bound to the reader's `expected_lease_id` (set at
//!   construction); a mismatching `lease_id` aborts the stream with
//!   `WrongLeaseId` BEFORE any seq/terminal check runs.
//! - Each lease's stream ends with exactly one terminal frame
//!   (`Result` or `Error`). Any frame after a terminal is
//!   `UnexpectedFrameAfterTerminal`.
//! - A line whose payload exceeds `max_frame_bytes` (default 64 KiB)
//!   aborts the stream with `FrameTooLarge` before the whole line is
//!   buffered, so the bound caps allocation, not just rejection.
//! - EOF on a frame boundary (no partial line) yields `StreamEnd`.
//! - EOF mid-frame (partial JSON) is `MalformedFrame`.

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use voom_core::LeaseId;

use crate::{ProgressFrame, ProtocolError};

/// Largest NDJSON frame payload a reader accepts; every worker result must fit one frame.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// Retain a UTF-8 diagnostic tail, reporting the exact decoded-byte loss.
/// Two copies, even with six-byte JSON escapes, leave room for fixed error-frame context.
#[must_use]
pub fn bounded_error_diagnostic(diagnostic: &str) -> String {
    const MAX_DIAGNOSTIC_BYTES: usize = 4096;
    if diagnostic.len() <= MAX_DIAGNOSTIC_BYTES {
        return diagnostic.to_owned();
    }
    let mut start = diagnostic.len() - MAX_DIAGNOSTIC_BYTES;
    while !diagnostic.is_char_boundary(start) {
        start += 1;
    }
    format!("[truncated {start} UTF-8 bytes] {}", &diagnostic[start..])
}

/// One outcome from `NdjsonReader::next_frame`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NdjsonOutcome {
    /// Non-terminal frame (`Progress`).
    Frame(ProgressFrame),
    /// Stream closed on a frame boundary without a terminal frame (clean
    /// EOF). A stream that ends mid-line is `MalformedFrame`, not this.
    StreamEnd,
    /// Terminal frame (`Result` or `Error`) delivered. Subsequent
    /// `next_frame` calls return `UnexpectedFrameAfterTerminal`.
    Terminated(ProgressFrame),
}

pub struct NdjsonReader<R: AsyncRead + Unpin> {
    reader: BufReader<R>,
    expected_lease_id: LeaseId,
    last_seq: Option<u64>,
    terminal_seen: bool,
    max_frame_bytes: usize,
    line_buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> std::fmt::Debug for NdjsonReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NdjsonReader")
            .field("expected_lease_id", &self.expected_lease_id)
            .field("last_seq", &self.last_seq)
            .field("terminal_seen", &self.terminal_seen)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .finish_non_exhaustive()
    }
}

impl<R: AsyncRead + Unpin> NdjsonReader<R> {
    #[must_use]
    pub fn new(reader: R, expected_lease_id: LeaseId) -> Self {
        Self {
            reader: BufReader::new(reader),
            expected_lease_id,
            last_seq: None,
            terminal_seen: false,
            max_frame_bytes: MAX_FRAME_BYTES,
            line_buf: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_max_frame_bytes(mut self, max: usize) -> Self {
        self.max_frame_bytes = max;
        self
    }

    /// Read the next NDJSON frame. Returns one of:
    ///   - `Frame(progress)` — non-terminal frame; caller should call again.
    ///   - `Terminated(frame)` — terminal `Result` / `Error` delivered.
    ///   - `StreamEnd` — clean EOF on a frame boundary before terminal.
    ///
    /// Calls after `Terminated` return
    /// `ProtocolError::UnexpectedFrameAfterTerminal`.
    ///
    /// Cancellation-safe: dropping this future preserves any consumed partial
    /// line. The next call on this reader resumes that same frame.
    ///
    /// On any contract violation, returns `Err(ProtocolError)` and the
    /// stream is considered aborted.
    pub async fn next_frame(&mut self) -> Result<NdjsonOutcome, ProtocolError> {
        if self.terminal_seen {
            return Err(ProtocolError::UnexpectedFrameAfterTerminal);
        }

        // Dropped duplicate-seq frames are consumed iteratively. Recursing per
        // dropped frame (even boxed) polls each call on the current stack when
        // reads resolve synchronously, so a long run of duplicates would
        // exhaust the stack and abort the task.
        loop {
            let had_newline = self.read_capped_line().await?;

            if self.line_buf.is_empty() {
                // Clean EOF on a frame boundary (nothing buffered).
                return Ok(NdjsonOutcome::StreamEnd);
            }

            if !had_newline {
                // EOF inside a frame without a terminating newline. The Phase 1
                // design treats this as MalformedFrame (truncated JSON), NOT
                // StreamEnd — a stream that ends mid-line is by definition
                // truncated, distinct from a clean close on a frame boundary.
                return Err(ProtocolError::MalformedFrame {
                    detail: format!(
                        "stream truncated mid-frame: {} bytes accumulated without newline",
                        self.line_buf.len()
                    ),
                });
            }

            // `read_capped_line` returned `true`, so the last byte is `\n`.
            let payload_len = self.line_buf.len() - 1;

            // A chunk that carried the terminating newline is appended whole, so
            // a line whose newline lands past the bound is caught here even
            // though `read_capped_line` stops before the bound only for
            // newline-free chunks.
            if payload_len > self.max_frame_bytes {
                return Err(ProtocolError::FrameTooLarge {
                    bytes: payload_len as u64,
                    max: self.max_frame_bytes as u64,
                });
            }

            let json_slice = &self.line_buf[..payload_len];
            let frame: ProgressFrame =
                serde_json::from_slice(json_slice).map_err(|e| ProtocolError::MalformedFrame {
                    detail: format!("json decode: {e}"),
                })?;
            // Clear only a complete line. A cancelled read must retain bytes
            // already consumed from the transport, including after duplicates.
            self.line_buf.clear();

            // Lease boundary BEFORE seq / terminal logic.
            if frame.lease_id() != self.expected_lease_id {
                return Err(ProtocolError::WrongLeaseId {
                    expected: self.expected_lease_id,
                    got: frame.lease_id(),
                });
            }

            // Seq monotonicity.
            let got_seq = frame.seq();
            match self.last_seq {
                None => {
                    if got_seq != 0 {
                        return Err(ProtocolError::OutOfOrderFrame {
                            expected_seq: 0,
                            got_seq,
                        });
                    }
                }
                Some(last) => {
                    if got_seq <= last {
                        // Duplicate / lower seq → drop and read the next line.
                        continue;
                    }
                    if got_seq != last + 1 {
                        return Err(ProtocolError::OutOfOrderFrame {
                            expected_seq: last + 1,
                            got_seq,
                        });
                    }
                }
            }
            self.last_seq = Some(got_seq);

            return if frame.is_terminal() {
                self.terminal_seen = true;
                Ok(NdjsonOutcome::Terminated(frame))
            } else {
                Ok(NdjsonOutcome::Frame(frame))
            };
        }
    }

    /// Read one line (up to and including the terminating `\n`) into
    /// `self.line_buf`, capping the buffered bytes at the frame bound. Returns
    /// `Ok(true)` when a newline terminated the line, `Ok(false)` on EOF.
    ///
    /// Fails with `FrameTooLarge` as soon as a newline-free run exceeds
    /// `max_frame_bytes`, so an unterminated line cannot grow the buffer without
    /// limit: memory is bounded to `max_frame_bytes` plus at most one
    /// `BufReader` fill, not the line length.
    async fn read_capped_line(&mut self) -> Result<bool, ProtocolError> {
        loop {
            let chunk =
                self.reader
                    .fill_buf()
                    .await
                    .map_err(|e| ProtocolError::ConnectionLost {
                        detail: format!("read error: {e}"),
                    })?;

            if chunk.is_empty() {
                return Ok(false); // EOF
            }

            if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                self.line_buf.extend_from_slice(&chunk[..=nl]);
                self.reader.consume(nl + 1);
                return Ok(true);
            }

            let consumed = chunk.len();
            self.line_buf.extend_from_slice(chunk);
            self.reader.consume(consumed);

            if self.line_buf.len() > self.max_frame_bytes {
                return Err(ProtocolError::FrameTooLarge {
                    bytes: self.line_buf.len() as u64,
                    max: self.max_frame_bytes as u64,
                });
            }
        }
    }
}

pub struct NdjsonWriter<W: AsyncWrite + Unpin> {
    writer: W,
    bound_lease_id: LeaseId,
    next_seq: u64,
    terminal_sent: bool,
}

impl<W: AsyncWrite + Unpin> std::fmt::Debug for NdjsonWriter<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NdjsonWriter")
            .field("bound_lease_id", &self.bound_lease_id)
            .field("next_seq", &self.next_seq)
            .field("terminal_sent", &self.terminal_sent)
            .finish_non_exhaustive()
    }
}

impl<W: AsyncWrite + Unpin> NdjsonWriter<W> {
    #[must_use]
    pub fn new(writer: W, bound_lease_id: LeaseId) -> Self {
        Self {
            writer,
            bound_lease_id,
            next_seq: 0,
            terminal_sent: false,
        }
    }

    /// The next seq value the writer will assign on `emit`.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Write one frame. The caller does NOT set `seq`; the writer
    /// assigns it monotonically. The frame's `lease_id` must match
    /// `bound_lease_id`; mismatch returns `Err(WrongLeaseId)` and the
    /// frame is NOT written. A second terminal frame returns
    /// `Err(MalformedFrame)` and is NOT written.
    pub async fn emit(&mut self, mut frame: ProgressFrame) -> Result<(), ProtocolError> {
        if self.terminal_sent {
            return Err(ProtocolError::MalformedFrame {
                detail: "second terminal frame".to_owned(),
            });
        }
        if frame.lease_id() != self.bound_lease_id {
            return Err(ProtocolError::WrongLeaseId {
                expected: self.bound_lease_id,
                got: frame.lease_id(),
            });
        }
        // Re-assign seq using the writer's counter.
        set_frame_seq(&mut frame, self.next_seq);
        self.next_seq += 1;

        let mut bytes = serde_json::to_vec(&frame).map_err(|e| ProtocolError::MalformedFrame {
            detail: format!("json encode: {e}"),
        })?;
        bytes.push(b'\n');
        self.writer
            .write_all(&bytes)
            .await
            .map_err(|e| ProtocolError::MalformedFrame {
                detail: format!("write error: {e}"),
            })?;

        if frame.is_terminal() {
            self.terminal_sent = true;
        }
        Ok(())
    }

    pub async fn flush_and_close(mut self) -> std::io::Result<()> {
        self.writer.flush().await?;
        self.writer.shutdown().await
    }
}

fn set_frame_seq(frame: &mut ProgressFrame, seq: u64) {
    match frame {
        ProgressFrame::Progress { seq: s, .. }
        | ProgressFrame::ToolRun { seq: s, .. }
        | ProgressFrame::Result { seq: s, .. }
        | ProgressFrame::Error { seq: s, .. } => *s = seq,
    }
}

#[cfg(test)]
#[path = "ndjson_test.rs"]
mod tests;
