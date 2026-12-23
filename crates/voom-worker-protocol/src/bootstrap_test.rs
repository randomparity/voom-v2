use std::io::{self, Read};

use tokio::sync::oneshot;

use super::*;

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("closed"))
    }
}

#[test]
fn eof_after_data_signals_shutdown() {
    let (tx, mut rx) = oneshot::channel();

    shutdown_at_reader_end(&b"ignored input"[..], tx);

    assert_eq!(rx.try_recv(), Ok(()));
}

#[test]
fn read_error_signals_shutdown() {
    let (tx, mut rx) = oneshot::channel();

    shutdown_at_reader_end(FailingReader, tx);

    assert_eq!(rx.try_recv(), Ok(()));
}
