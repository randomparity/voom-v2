//! Test helper: count the SQL statements a future runs.
//!
//! sqlx logs one `tracing` event with target `sqlx::query` per statement, from
//! the connection's worker thread, so the counter must be global rather than
//! thread-local. Only pools built by [`cp_with_statement_events`] log (the
//! production pool disables statement logging), and a process-wide gate keeps at
//! most one such control plane alive at a time, which makes the count exact.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};

use tokio::sync::{Mutex, MutexGuard};
use tracing::Subscriber;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

static STATEMENTS: AtomicUsize = AtomicUsize::new(0);
static GATE: Mutex<()> = Mutex::const_new(());
static INSTALL: Once = Once::new();

struct StatementCounter;

impl<S: Subscriber> Layer<S> for StatementCounter {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            STATEMENTS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Holds the process-wide gate for the lifetime of a counted control plane.
pub(crate) struct CountingGate {
    _guard: MutexGuard<'static, ()>,
}

/// Run `future`, returning its output and the number of statements it executed.
pub(crate) async fn count_statements<T>(
    _gate: &CountingGate,
    future: impl Future<Output = T>,
) -> (T, usize) {
    STATEMENTS.store(0, Ordering::Relaxed);
    let output = future.await;
    (output, STATEMENTS.load(Ordering::Relaxed))
}

/// A control plane over a fresh migrated database whose pool logs statements
/// through `tracing`, plus the gate that makes counting exact.
pub(crate) async fn cp_with_statement_events() -> (
    crate::ControlPlane,
    voom_test_support::TempDatabase,
    CountingGate,
) {
    use sqlx::ConnectOptions;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let gate = CountingGate {
        _guard: GATE.lock().await,
    };
    INSTALL.call_once(|| {
        // Fails only if another global subscriber exists in this test binary.
        tracing::subscriber::set_global_default(Registry::default().with(StatementCounter))
            .unwrap();
    });
    let (seeded, tmp) = crate::cases::cp().await;
    drop(seeded);
    let options = SqliteConnectOptions::new()
        .filename(tmp.path())
        .foreign_keys(true)
        .log_statements(tracing::log::LevelFilter::Debug);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let cp = crate::ControlPlane::new_unchecked(
        pool.into(),
        Arc::new(voom_core::SystemClock),
        Arc::new(std::sync::Mutex::new(
            voom_core::rng_test_support::FrozenRng::new(u32::MAX),
        )),
    )
    .with_local_node_id(Some(voom_core::NodeId(9_000_001)));
    (cp, tmp, gate)
}
