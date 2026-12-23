//! Captures the log lines a test emits on its own thread.

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

pub(crate) struct LogWriter(LogBuffer);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for LogBuffer {
    type Writer = LogWriter;

    fn make_writer(&'writer self) -> Self::Writer {
        LogWriter(self.clone())
    }
}

/// Keeps a thread-scoped log capture alive together with the dispatcher that protects it.
pub(crate) struct LogCapture {
    _default: tracing::subscriber::DefaultGuard,
    _interest_peer: tracing::Dispatch,
}

impl LogBuffer {
    /// Installs this buffer as the current thread's subscriber.
    ///
    /// tracing-core caches each callsite's interest process-wide. While exactly one dispatcher
    /// is registered, it computes that interest from the default subscriber of whichever thread
    /// first reaches the callsite, so a parallel test without a subscriber can cache a
    /// warning as never-enabled and starve this capture (#609). A second live dispatcher makes
    /// registration consult every registered dispatcher, so the capture's interest counts. One
    /// tracing-core window remains: a callsite's very first registration that started before
    /// this capture existed can still finish by storing its single-dispatcher interest.
    pub(crate) fn capture(&self) -> LogCapture {
        let interest_peer = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(self.clone())
            .finish();
        LogCapture {
            _default: tracing::subscriber::set_default(subscriber),
            _interest_peer: interest_peer,
        }
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .unwrap()
    }
}
