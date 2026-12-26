use std::path::Path;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{ConnectOptions, Connection, SqlitePool};
use voom_core::VoomError;

/// How long one statement waits for `SQLite`'s write lock before giving up.
///
/// Lock-wait budget: wait out transient write contention instead of surfacing a
/// spurious `SQLITE_BUSY` -> `DB_UNREACHABLE`. 30s is deliberately generous
/// because a lock holder can be descheduled for several seconds under load
/// (first observed as flakes on a CPU-starved parallel test suite). Genuine
/// deadlocks are reported separately and do not consume this budget, so the
/// longer wait only affects real, transient contention.
///
/// This is the innermost rung of the control-path budget ladder: every layer
/// that can observe a lock wait must outlast it. See
/// `voom-node-agent/tests/budget_ladder.rs`.
pub const LOCK_WAIT_BUDGET: Duration = Duration::from_secs(30);

/// How long a caller waits for a free pooled connection before giving up.
///
/// With a single `SQLite` writer, write transactions can each hold their
/// connection for up to [`LOCK_WAIT_BUDGET`] while waiting out lock contention
/// (more so for the `BEGIN IMMEDIATE` paths, which hold the connection across
/// the whole lock wait). Without this, a saturated pool makes new callers block
/// forever; this surfaces a clean error instead. Sized at [`LOCK_WAIT_BUDGET`]
/// plus headroom so it only fires under genuine sustained saturation.
pub const POOL_ACQUIRE_BUDGET: Duration = Duration::from_secs(45);

/// Open a `SQLite` pool against an existing database. **Never creates the main
/// database file or parent directories.** On-disk pools may create normal `SQLite`
/// WAL sidecars (`-wal`/`-shm`). Test fixtures use this raw variant; production
/// callers use [`StorePool::connect`].
#[cfg(any(test, feature = "test"))]
pub async fn connect(url: &str) -> Result<SqlitePool, VoomError> {
    connect_inner(url, /* create = */ false).await
}

/// Open a `SQLite` pool, creating the database file and any missing parent
/// directories. Only `init()` should call this.
pub(crate) async fn connect_or_create(url: &str) -> Result<SqlitePool, VoomError> {
    connect_inner(url, /* create = */ true).await
}

async fn connect_inner(url: &str, create: bool) -> Result<SqlitePool, VoomError> {
    let is_memory = url_is_memory(url);

    if create && !is_memory {
        ensure_parent_dir(url)?;
    }

    let mut options: SqliteConnectOptions = url
        .parse()
        .map_err(|e| VoomError::database_context(format!("invalid sqlite url {url:?}"), e))?;

    options = options
        .create_if_missing(create || is_memory)
        .foreign_keys(true)
        .busy_timeout(LOCK_WAIT_BUDGET);

    if is_memory {
        options = options.shared_cache(true);
    } else {
        options = options
            .journal_mode(SqliteJournalMode::Wal)
            // WAL + NORMAL is the safe, standard pairing: commits stay durable
            // (the WAL header is fsynced) and the only crash-loss window is the
            // last few committed transactions, never corruption. sqlx defaults
            // to FULL, which fsyncs on every commit — needless overhead here.
            // Set explicitly so the durability/throughput tradeoff is intentional
            // rather than an unstated default for the "durable tickets" invariant.
            .synchronous(SqliteSynchronous::Normal);
    }

    // On-disk pools use WAL so operator processes can read committed snapshots
    // while another process is writing. This may create normal SQLite -wal/-shm
    // sidecars for existing DB files; connect() still never creates the main DB
    // file, parent directories, migration rows, or schema.

    let pool_size = if is_memory { 1 } else { 8 };

    options = options.disable_statement_logging();

    let mut pool = SqlitePoolOptions::new()
        .max_connections(pool_size)
        .min_connections(u32::from(is_memory))
        .acquire_timeout(POOL_ACQUIRE_BUDGET);
    if !is_memory {
        pool = pool.before_acquire(|conn, _| {
            Box::pin(async move {
                // After the pool ping drains queued rollbacks, SQLITE_FULL can
                // still leave SQLx counting a transaction SQLite ended (ADR 0186).
                if !conn.is_in_transaction() {
                    return Ok(true);
                }
                // SQLite also accepts memory URIs outside our URL conventions.
                // Closing their last connection would erase committed data.
                // The resolved path may contain arbitrary bytes on Unix.
                let main = sqlx::query_as::<_, (i64, String, Vec<u8>)>("PRAGMA database_list")
                    .fetch_one(conn)
                    .await;
                match main {
                    Ok((0, name, file)) if name == "main" => Ok(file.is_empty()),
                    _ => {
                        tracing::warn!("cannot confirm disk backing; keeping SQLite connection");
                        Ok(true)
                    }
                }
            })
        });
    }
    pool.connect_with(options).await.map_err(|e| {
        VoomError::database(format!(
            "pool open failed for {url:?} (create={create}): {e}"
        ))
    })
}

/// Opaque handle to the `SQLite` pool. It is the argument type of the named
/// transaction openers in [`crate::tx`] (ADR 0157).
///
/// Production callers open an existing database through [`StorePool::connect`].
/// Raw fixture access is available only with the `test` feature.
///
/// ```no_run
/// async fn open(url: &str) -> Result<voom_store::StorePool, voom_core::VoomError> {
///     voom_store::StorePool::connect(url).await
/// }
/// ```
#[cfg_attr(
    not(feature = "test"),
    doc = r#"
```compile_fail
use voom_store::connect;
```

```compile_fail
use voom_store::pool::connect;
```

```compile_fail
fn wrap(pool: &sqlx::SqlitePool) { let _ = voom_store::StorePool::wrap(pool); }
```

```compile_fail
fn convert(pool: sqlx::SqlitePool) { let _: voom_store::StorePool = pool.into(); }
```

```compile_fail
fn borrow(pool: &voom_store::StorePool) { let _ = pool.as_raw(); }
```

"#
)]
#[derive(Clone, Debug)]
pub struct StorePool(SqlitePool);

impl StorePool {
    /// Open an existing database without creating its file, parents or schema.
    ///
    /// # Errors
    /// Returns the existing pool-opening diagnostic if the database cannot be opened.
    pub async fn connect(url: &str) -> Result<Self, VoomError> {
        connect_inner(url, false).await.map(Self)
    }

    /// Clone a raw pool handle for repository implementations inside this crate.
    #[cfg(not(any(test, feature = "test")))]
    pub(crate) fn wrap(pool: &SqlitePool) -> Self {
        Self(pool.clone())
    }

    /// Wrap a raw pool by cloning its shared handle.
    ///
    /// Available only to test fixtures.
    #[cfg(any(test, feature = "test"))]
    #[must_use]
    pub fn wrap(pool: &SqlitePool) -> Self {
        Self(pool.clone())
    }

    /// Borrow the raw pool (test fixtures only).
    #[cfg(any(test, feature = "test"))]
    #[must_use]
    pub fn as_raw(&self) -> &SqlitePool {
        &self.0
    }

    /// Borrow the raw pool for repository implementations inside this crate.
    pub(crate) fn raw_pool(&self) -> &SqlitePool {
        &self.0
    }

    /// Unwrap into the raw pool for repository implementations inside this crate.
    pub(crate) fn into_inner(self) -> SqlitePool {
        self.0
    }
}

#[cfg(any(test, feature = "test"))]
impl From<SqlitePool> for StorePool {
    fn from(pool: SqlitePool) -> Self {
        Self(pool)
    }
}

/// Extract the filesystem path from a `sqlite:` URL and create any missing
/// parent directories. Accepts `sqlite:///abs/path`, `sqlite://relative/path`,
/// `sqlite:/abs/path`, and bare `path` forms.
/// Recognize the memory URLs for our single-connection settings, never via substring
/// match. A legitimate on-disk path like `/tmp/foo:memory:bar.db` is NOT a
/// memory URL, and the read-side `connect()` must keep its no-create
/// invariant for such paths.
///
/// sqlx 0.8.6 only special-cases the raw database name `:memory:`. The
/// slash-prefixed `/:memory:` is an absolute path to a file named
/// `:memory:` and must remain on-disk; classifying it as memory would let
/// `create_if_missing` create that file from a read-side path.
///
/// Accepted memory forms:
///   * `:memory:`
///   * `sqlite::memory:`
///   * Either of the above with a `?cache=…` query string
///   * Any URL whose query string contains `mode=memory`
fn url_is_memory(url: &str) -> bool {
    let stripped = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .unwrap_or(url);
    let (path, query) = stripped.split_once('?').unwrap_or((stripped, ""));
    let bare_memory = path == ":memory:";
    let mode_memory = query.split('&').any(|pair| pair == "mode=memory");
    bare_memory || mode_memory
}

fn ensure_parent_dir(url: &str) -> Result<(), VoomError> {
    let path_str = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .unwrap_or(url);

    let path_str = path_str.split('?').next().unwrap_or(path_str);

    if path_str.is_empty() {
        return Ok(());
    }

    let path = Path::new(path_str);
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(parent).map_err(|e| {
        VoomError::database(format!(
            "could not create database parent directory {}: {e}",
            parent.display()
        ))
    })
}

#[cfg(test)]
#[path = "pool_test.rs"]
mod tests;
