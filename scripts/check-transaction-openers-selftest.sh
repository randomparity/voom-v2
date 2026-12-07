#!/usr/bin/env bash
# Self-test for check-transaction-openers.sh. Lays out crate-shaped fixture
# trees in a throwaway root, runs the real guard, and asserts its exit code.
# Wired into `just ci` so the guard's ast-grep rule cannot silently rot.
#
# Every fixture is asserted in both directions: the behavior holds, and a
# fixture inverted to remove the hazard flips the verdict. A guard that only
# ever sees violations proves nothing about what it lets through.

set -euo pipefail

script_dir=$(cd "$(dirname "$0")" && pwd)
check="$script_dir/check-transaction-openers.sh"

failures=0
checks=0

# fixture <name> <expected-exit> <relative-path-under-root> <rust-source>
#
# The path is relative to the fake `crates/` root, so a fixture can place itself
# in an excluded location (a test file, the opener module) and prove the
# exclusion works.
fixture() {
	local name="$1" want="$2" rel="$3" body="$4" companion="${5-}"
	local work got=0
	work=$(mktemp -d)
	mkdir -p "$work/crates/$(dirname "$rel")"
	printf '%s\n' "$body" >"$work/crates/$rel"
	# An exclusion fixture places its only source in an excluded location, which
	# would leave no production sources at all -- and the guard rightly exits 2
	# on an empty tree. A clean companion keeps the tree non-empty, so the
	# assertion is "the excluded opener was not reported" rather than "nothing
	# was scanned".
	if [[ -n "$companion" ]]; then
		mkdir -p "$work/crates/voom-store/src/repo"
		printf '%s\n' "$companion" >"$work/crates/voom-store/src/repo/clean.rs"
	fi
	("$check" "$work/crates" >"$work/out" 2>&1) || got=$?
	checks=$((checks + 1))
	if [[ "$got" -ne "$want" ]]; then
		echo "FAIL [$name]: expected exit $want, got $got" >&2
		sed 's/^/    /' "$work/out" >&2
		failures=$((failures + 1))
	fi
	rm -rf "$work"
}

# --- The hazard: a pool-level opener outside the helper module ---

fixture direct_begin 1 'voom-store/src/repo/thing.rs' '
impl Repo {
    async fn f(&self) -> R {
        let mut tx = self.pool.begin().await?;
        tx.commit().await?;
        Ok(())
    }
}'

fixture direct_begin_with 1 'voom-store/src/repo/thing.rs' '
impl Repo {
    async fn f(&self) -> R {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        tx.commit().await?;
        Ok(())
    }
}'

# Most openers in this codebase are written as a multi-line chain. A line-based
# matcher misses these; the whole reason the guard uses ast-grep.
fixture multiline_chain 1 'voom-store/src/repo/thing.rs' '
impl Repo {
    async fn f(&self) -> R {
        let mut tx = self
            .pool
            .begin()
            .await?;
        tx.commit().await?;
        Ok(())
    }
}'

fixture bare_pool_local 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut tx = pool.begin().await?;
    tx.commit().await?;
    Ok(())
}'

# A connection-level custom-statement open: the receiver is not named `pool`,
# which is what hid debt 0005's init.rs site from the guard.
fixture conn_begin_with 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire().await?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    tx.commit().await?;
    Ok(())
}'

fixture arbitrary_receiver_begin_with 1 'voom-store/src/repo/thing.rs' '
async fn f(c: &mut SqliteConnection) -> R {
    let mut tx = c.begin_with("BEGIN IMMEDIATE").await?;
    tx.commit().await?;
    Ok(())
}'

# A plain `.begin()` on a pooled connection is the same deferred BEGIN with a
# receiver name that says nothing. Matched by provenance, not name.
fixture conn_begin_from_acquire 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire().await?;
    let mut tx = conn.begin().await?;
    tx.commit().await?;
    Ok(())
}'

fixture conn_begin_from_acquire_chain 1 'voom-store/src/repo/thing.rs' '
async fn f(&self) -> R {
    let mut handle = self
        .pool
        .acquire()
        .await
        .map_err(|e| VoomError::database_context("acquire", e))?;
    let mut tx = handle.begin().await?;
    tx.commit().await?;
    Ok(())
}'

fixture sqlite_connection_param_begin 1 'voom-store/src/repo/thing.rs' '
async fn f(c: &mut SqliteConnection) -> R {
    let mut tx = c.begin().await?;
    tx.commit().await?;
    Ok(())
}'

fixture pool_connection_param_begin 1 'voom-store/src/repo/thing.rs' '
async fn f(c: &mut PoolConnection<Sqlite>) -> R {
    let mut tx = c.begin().await?;
    tx.commit().await?;
    Ok(())
}'

fixture conn_begin_typed_let 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn: PoolConnection<Sqlite> = pool.acquire().await?;
    let mut tx = conn.begin().await?;
    Ok(())
}'

fixture conn_begin_reborrow 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire().await?;
    let mut tx = (&mut *conn).begin().await?;
    Ok(())
}'

fixture conn_begin_as_mut 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire().await?;
    let mut tx = conn.as_mut().begin().await?;
    Ok(())
}'

# Connection provenance beyond a direct `let c = ...acquire()`.
fixture conn_begin_acquire_timeout 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire_timeout(d).await?;
    let mut tx = conn.begin().await?;
    Ok(())
}'

fixture conn_begin_try_acquire 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.try_acquire().unwrap();
    let mut tx = conn.begin().await?;
    Ok(())
}'

fixture impl_acquire_param_begin 1 'voom-store/src/repo/thing.rs' '
async fn f<'"'"'a>(db: impl Acquire<'"'"'a, Database = Sqlite>) -> R {
    let mut tx = db.begin().await?;
    Ok(())
}'

fixture impl_acquire_ref_param_begin 1 'voom-store/src/repo/thing.rs' '
async fn f(db: &mut impl Acquire) -> R {
    let mut tx = db.begin().await?;
    Ok(())
}'

fixture mut_param_begin 1 'voom-store/src/repo/thing.rs' '
async fn f(mut c: &mut SqliteConnection) -> R {
    let mut tx = c.begin().await?;
    Ok(())
}'

fixture lifetime_param_begin 1 'voom-store/src/repo/thing.rs' '
async fn f<'"'"'a>(c: &'"'"'a mut sqlx::SqliteConnection) -> R {
    let mut tx = c.begin().await?;
    Ok(())
}'

fixture conn_typed_let_without_acquire 1 'voom-store/src/repo/thing.rs' '
async fn f(h: &mut Holder) -> R {
    let c: &mut SqliteConnection = h.conn();
    let mut tx = c.begin().await?;
    Ok(())
}'

fixture conn_begin_nested_in_branch 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool, go: bool) -> R {
    let mut conn = pool.acquire().await?;
    if go {
        let mut tx = conn.begin().await?;
    }
    Ok(())
}'

# Reborrowed receivers.
fixture conn_begin_double_reborrow 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire().await?;
    let mut tx = (&mut **conn).begin().await?;
    Ok(())
}'

fixture conn_begin_deref_mut 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire().await?;
    let mut tx = conn.deref_mut().begin().await?;
    Ok(())
}'

fixture conn_param_begin_double_reborrow 1 'voom-store/src/repo/thing.rs' '
async fn f(c: &mut PoolConnection<Sqlite>) -> R {
    let mut tx = (&mut **c).begin().await?;
    Ok(())
}'

# A connection held in a struct field, matched when the same file declares a
# connection-typed field of that name.
fixture field_conn_begin 1 'voom-store/src/repo/thing.rs' '
struct Repo { conn: SqliteConnection }
impl Repo {
    async fn f(&mut self) -> R {
        let mut tx = self.conn.begin().await?;
        Ok(())
    }
}'

fixture field_conn_begin_reborrow 1 'voom-store/src/repo/thing.rs' '
struct Repo { conn: PoolConnection<Sqlite> }
impl Repo {
    async fn f(&mut self) -> R {
        let mut tx = (&mut **self.conn).begin().await?;
        Ok(())
    }
}'

# A `tests.rs` under `src/` is no longer excluded: a test module of that name is
# rejected by check-test-layout.sh, so the name can only hide a production file.
fixture tests_rs_scanned 1 'voom-store/src/repo/artifacts/tests.rs' '
async fn seeds(pool: &SqlitePool) -> R {
    let mut tx = pool.begin().await.unwrap();
    Ok(())
}'

# --- Inverted: the same code, opened the sanctioned way ---

fixture helper_call 0 'voom-store/src/repo/thing.rs' '
use crate::tx::begin_read_then_write;
impl Repo {
    async fn f(&self) -> R {
        let mut tx = begin_read_then_write(&self.pool, "thing: f").await?;
        tx.commit().await?;
        Ok(())
    }
}'

fixture helper_call_write_first 0 'voom-store/src/repo/thing.rs' '
use crate::tx::begin_write_first;
impl Repo {
    async fn f(&self) -> R {
        let mut tx = begin_write_first(&self.pool, "thing: f").await?;
        tx.commit().await?;
        Ok(())
    }
}'

# `begin_serialized_read` is the one whose name sits closest to the rule: it
# wraps `pool.begin_with("BEGIN IMMEDIATE")`. A call site is a free function
# call, not a method call on a pool, so the rule must not match it -- and if a
# future edit relaxed the pattern to a bare name match, this fixture reddens.
fixture helper_call_serialized_read 0 'voom-store/src/repo/thing.rs' '
use crate::tx::begin_serialized_read;
impl Repo {
    async fn f(&self) -> R {
        let mut tx = begin_serialized_read(&self.pool, "thing: f").await?;
        tx.commit().await?;
        Ok(())
    }
}'

# --- A savepoint is not a pool-level opener ---
#
# `tx.begin()` on a live handle nests inside an existing transaction. It cannot
# upgrade a pool lock, so it is not this rule's business. If the receiver
# constraint were dropped, this fixture would start failing.

fixture savepoint 0 'voom-store/src/repo/thing.rs' '
impl Repo {
    async fn f(&self, tx: &mut Transaction<Sqlite>) -> R {
        let mut sp = tx.begin().await?;
        sqlx::query("UPDATE t SET v = 1").execute(&mut *sp).await?;
        sp.commit().await?;
        Ok(())
    }
}'

# ...and neither is a savepoint on a handle the function owns outright.
fixture savepoint_owned_handle 0 'voom-store/src/repo/thing.rs' '
impl Repo {
    async fn f(mut tx: Transaction<Sqlite>) -> R {
        let mut sp = tx.begin().await?;
        sp.commit().await?;
        Ok(())
    }
}'

# A function that also acquires a connection must not taint a savepoint on a
# different receiver: the connection is bound to `conn`, the savepoint to `tx`.
fixture savepoint_beside_acquire 0 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool, tx: &mut Transaction<Sqlite>) -> R {
    let mut conn = pool.acquire().await?;
    let mut sp = tx.begin().await?;
    sp.commit().await?;
    Ok(())
}'

# A reborrowed savepoint is still a savepoint: the receiver is a `Transaction`,
# which binds from neither `acquire*` nor a connection-typed parameter.
fixture savepoint_reborrow 0 'voom-store/src/repo/thing.rs' '
async fn f(tx: &mut Transaction<Sqlite>) -> R {
    let mut sp = (&mut *tx).begin().await?;
    sp.commit().await?;
    Ok(())
}'

fixture savepoint_double_reborrow 0 'voom-store/src/repo/thing.rs' '
async fn f(tx: &mut Transaction<Sqlite>) -> R {
    let mut sp = (&mut **tx).begin().await?;
    sp.commit().await?;
    Ok(())
}'

fixture savepoint_deref_mut 0 'voom-store/src/repo/thing.rs' '
async fn f(tx: &mut Transaction<Sqlite>) -> R {
    let mut sp = tx.deref_mut().begin().await?;
    sp.commit().await?;
    Ok(())
}'

fixture savepoint_as_mut 0 'voom-store/src/repo/thing.rs' '
async fn f(tx: &mut Transaction<Sqlite>) -> R {
    let mut sp = tx.as_mut().begin().await?;
    sp.commit().await?;
    Ok(())
}'

# The parameter type is anchored to its outermost type: a connection nested in a
# generic argument is not a connection.
fixture savepoint_transaction_of_connection 0 'voom-store/src/repo/thing.rs' '
async fn f(tx: &mut Transaction<SqliteConnection>) -> R {
    let mut sp = tx.begin().await?;
    Ok(())
}'

fixture savepoint_wrapped_pool_connection 0 'voom-store/src/repo/thing.rs' '
async fn f(tx: &mut Wrapper<PoolConnection<Sqlite>>) -> R {
    let mut sp = tx.begin().await?;
    Ok(())
}'

# A field savepoint is not flagged while the connection-typed field has another
# name.
fixture field_savepoint 0 'voom-store/src/repo/thing.rs' '
struct Repo { conn: SqliteConnection, tx: Transaction<Sqlite> }
impl Repo {
    async fn f(&mut self) -> R {
        let mut sp = self.tx.begin().await?;
        Ok(())
    }
}'

# A name reused in different blocks: the connection binding does not reach a
# savepoint made in a sibling block.
fixture name_reused_across_blocks 0 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool, tx: &mut Transaction<Sqlite>) -> R {
    {
        let mut h = pool.acquire().await?;
        h.ping().await?;
    }
    {
        let h = tx;
        let mut sp = h.begin().await?;
    }
    Ok(())
}'

fixture mut_ref_receiver 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut conn = pool.acquire().await?;
    let mut tx = (&mut conn).begin().await?;
    Ok(())
}'

fixture destructured_acquire 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let (mut c, n) = (pool.acquire().await?, 1);
    let mut tx = c.begin().await?;
    Ok(())
}'

fixture closure_param 1 'voom-store/src/repo/thing.rs' '
async fn f() -> R {
    let run = |c: &mut SqliteConnection| async move { c.begin().await };
    Ok(())
}'

# --- Residual boundary, pinned from both sides ---
#
# What a syntax tree cannot see. If ast-grep or the rule ever gains the type
# information, these flip and the boundary comment in the guard should shrink.

# Not detected: a connection from a helper not named `acquire*`, with no type.
fixture boundary_unknown_helper_missed 0 'voom-store/src/repo/thing.rs' '
async fn f(&self) -> R {
    let mut c = self.checkout().await?;
    let mut tx = c.begin().await?;
    Ok(())
}'

# Detected by annotation: the same helper with a declared connection type.
fixture boundary_unknown_helper_annotated 1 'voom-store/src/repo/thing.rs' '
async fn f(&self) -> R {
    let mut c: PoolConnection<Sqlite> = self.checkout().await?;
    let mut tx = c.begin().await?;
    Ok(())
}'

# Over-reported: a name rebound in the same block cannot be told apart.
fixture boundary_same_block_rebind_overreports 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut h = pool.acquire().await?;
    let mut h = begin_read_only(pool, "x").await?;
    let mut sp = h.begin().await?;
    Ok(())
}'

# Over-reported: the enclosing-block search crosses nested blocks and nested fns.
fixture boundary_nested_block_rebind_overreports 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut c = pool.acquire().await?;
    {
        let mut c = begin_read_only(pool, "x").await?;
        let mut sp = c.begin().await?;
    }
    Ok(())
}'

fixture boundary_nested_fn_overreports 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut c = pool.acquire().await?;
    async fn g(c: &mut Transaction<Sqlite>) -> R {
        let mut sp = c.begin().await?;
        Ok(())
    }
    Ok(())
}'

# Not detected: a generic bound, a wrapped connection type, a field on another
# receiver, UFCS, and an `if let` binding.
fixture boundary_generic_bound_missed 0 'voom-store/src/repo/thing.rs' '
async fn f<E: Acquire<Database = Sqlite>>(db: E) -> R {
    let mut tx = db.begin().await?;
    Ok(())
}'

fixture boundary_option_param_missed 0 'voom-store/src/repo/thing.rs' '
async fn f(c: Option<&mut SqliteConnection>) -> R {
    if let Some(c) = c {
        let mut tx = c.begin().await?;
    }
    Ok(())
}'

fixture boundary_other_receiver_field_missed 0 'voom-store/src/repo/thing.rs' '
struct Repo { conn: SqliteConnection }
async fn f(r: &mut Repo) -> R {
    let mut tx = r.conn.begin().await?;
    Ok(())
}'

fixture boundary_ufcs_missed 0 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let mut c = pool.acquire().await?;
    let mut tx = Acquire::begin(&mut *c).await?;
    Ok(())
}'

fixture boundary_if_let_missed 0 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    if let Some(mut c) = pool.try_acquire() {
        let mut tx = c.begin().await?;
    }
    Ok(())
}'

# Over-reported: an `acquire*(` call anywhere in the initializer.
fixture boundary_initializer_text_overreports 1 'voom-store/src/repo/thing.rs' '
async fn f(pool: &SqlitePool) -> R {
    let (mut tx, n) = (begin_read_only(pool, "x").await?, pool.acquire_count());
    let mut sp = tx.begin().await?;
    Ok(())
}'

# Over-reported: a connection-typed field name shared with a savepoint field in
# the same file.
fixture boundary_field_name_overreports 1 'voom-store/src/repo/thing.rs' '
struct A { h: SqliteConnection }
struct B { h: Transaction<Sqlite> }
impl B {
    async fn f(&mut self) -> R {
        let mut sp = self.h.begin().await?;
        Ok(())
    }
}'

# --- Exclusions ---

# The helper module is the one place a bare opener belongs.
fixture opener_module 0 'voom-store/src/tx.rs' '
pub async fn begin_write_first(pool: &SqlitePool, context: &str) -> R {
    pool.begin().await.map_err(|e| VoomError::database_context(context, e))
}
pub async fn begin_read_then_write(pool: &SqlitePool, context: &str) -> R {
    pool.begin_with("BEGIN IMMEDIATE").await.map_err(|e| VoomError::database_context(context, e))
}' \
	'use crate::tx::begin_read_only;
impl Repo {
    async fn clean(&self) -> R {
        let mut tx = begin_read_only(&self.pool, "clean").await?;
        Ok(())
    }
}'

# Tests open transactions directly to build fixtures and to contend on purpose
# -- the contention tests in this very change do exactly that.
fixture sibling_test_source 0 'voom-store/src/repo/thing_test.rs' '
#[tokio::test]
async fn contends() {
    let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let blocked = pool.begin().await;
}' \
	'use crate::tx::begin_read_only;
impl Repo {
    async fn clean(&self) -> R {
        let mut tx = begin_read_only(&self.pool, "clean").await?;
        Ok(())
    }
}'

fixture integration_test_source 0 'voom-store/tests/it.rs' '
#[tokio::test]
async fn contends() {
    let writer = pool.begin().await.unwrap();
}' \
	'use crate::tx::begin_read_only;
impl Repo {
    async fn clean(&self) -> R {
        let mut tx = begin_read_only(&self.pool, "clean").await?;
        Ok(())
    }
}'

# Support crates exist to serve tests.
fixture support_crate 0 'voom-test-support/src/lib.rs' '
pub async fn seed(pool: &SqlitePool) -> R {
    let mut tx = pool.begin().await?;
    tx.commit().await?;
    Ok(())
}' \
	'use crate::tx::begin_read_only;
impl Repo {
    async fn clean(&self) -> R {
        let mut tx = begin_read_only(&self.pool, "clean").await?;
        Ok(())
    }
}'

# --- Anti-vacuity ---
#
# A boundary check has exactly one silent failure mode: the rule stops matching
# and every run reports a clean tree. Nothing inside the rule can detect that,
# so it is asserted from outside.

# A file ast-grep cannot parse yields no matches, and no matches reads as clean.
fixture unparseable_file 2 'voom-store/src/repo/thing.rs' '
impl Repo {
    async fn f(&self) -> R {
        let mut tx = self.pool.begin().await?;
    // deliberately unbalanced from here
'

# The guard must fail when handed a root with no production sources rather than
# reporting success over nothing.
checks=$((checks + 1))
empty_root=$(mktemp -d)
mkdir -p "$empty_root/crates"
empty_got=0
("$check" "$empty_root/crates" >"$empty_root/out" 2>&1) || empty_got=$?
if [[ "$empty_got" -ne 2 ]]; then
	echo "FAIL [empty_root]: expected exit 2 over an empty tree, got $empty_got" >&2
	failures=$((failures + 1))
fi
rm -rf "$empty_root"

# The live rule still matches the shape it exists to catch. `direct_begin` above
# covers this for a synthetic tree; this covers the real one, so a rule that
# rots against the actual codebase is caught even if every fixture still passes.
checks=$((checks + 1))
probe=$(mktemp -d)
mkdir -p "$probe/crates/voom-store/src/repo"
cat >"$probe/crates/voom-store/src/repo/probe.rs" <<'RS'
impl Repo {
    async fn probe(&self) -> R {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
RS
probe_got=0
("$check" "$probe/crates" >"$probe/out" 2>&1) || probe_got=$?
if [[ "$probe_got" -ne 1 ]]; then
	echo "FAIL [matcher_alive]: the rule no longer matches a known pool-level opener" >&2
	sed 's/^/    /' "$probe/out" >&2
	failures=$((failures + 1))
fi
rm -rf "$probe"

# --------------------------------------------------------------------------

if [[ "$failures" -ne 0 ]]; then
	echo "check-transaction-openers-selftest: $failures of $checks checks failed" >&2
	exit 1
fi
echo "check-transaction-openers-selftest: OK ($checks checks)"
