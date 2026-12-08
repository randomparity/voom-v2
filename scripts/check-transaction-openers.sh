#!/usr/bin/env bash
# Enforce that every pool-level transaction is opened by a named helper.
#
# Which BEGIN mode a transaction needs depends on what its first statement does.
# SQLite refuses a read->write lock upgrade with SQLITE_BUSY *without* invoking
# the busy handler, so a transaction that reads before it writes never consults
# busy_timeout and fails immediately under contention (issue #546). The author
# knows the shape while writing it; nothing downstream recovers it cheaply.
#
# So the shape is recorded in the opener's name, and this guard enforces that
# there is no other way to open one:
#
#   voom_store::tx::begin_read_then_write   BEGIN IMMEDIATE
#   voom_store::tx::begin_write_first       BEGIN
#   voom_store::tx::begin_read_only         BEGIN
#   voom_store::tx::begin_serialized_read   BEGIN IMMEDIATE
#
# Uses ast-grep (not ripgrep) so it matches real syntax-tree nodes: most openers
# in this codebase are multi-line `self\n.pool\n.begin()` chains that no line
# match sees, and a savepoint (`tx.begin()` on a live handle) must not be
# confused with a pool-level opener.
#
# See docs/adr/0086-transaction-openers-are-named-helpers.md,
# docs/adr/0083-read-then-write-transactions-begin-immediate.md, and AGENTS.md.

set -euo pipefail

if ! command -v ast-grep >/dev/null; then
	echo "check-transaction-openers: ast-grep is required. Run 'just setup' to install." >&2
	exit 2
fi

root="${1:-crates}"
if [[ ! -d "$root" ]]; then
	echo "check-transaction-openers: source root not found: $root" >&2
	exit 2
fi

# The one module allowed to call pool.begin*(): the helpers themselves.
opener_module="voom-store/src/tx.rs"

# Support crates exist to serve tests; production scope is the rest.
support_crates='voom-test-support|voom-fakes|voom-fake-support|voom-conformance'

source_files=()
while IFS= read -r source_file; do
	[[ -z "$source_file" ]] && continue
	source_files+=("$source_file")
done < <(find "$root" -type f -name '*.rs' \
	-path '*/src/*' \
	! -name '*_test.rs' \
	! -name 'test_support.rs' \
	! -path '*/tests/*' \
	! -path "*/$opener_module" |
	grep -Ev "/($support_crates)/" |
	sort)

if [[ "${#source_files[@]}" -eq 0 ]]; then
	echo "check-transaction-openers: no production sources found under $root" >&2
	exit 2
fi

# `constraints` is what separates a pool receiver from a live transaction
# handle for `begin()`: `tx.begin()` opens a savepoint, which cannot upgrade a
# pool lock and is not this rule's business. `begin_with` takes no such
# constraint: a custom-statement open on any receiver (`conn.begin_with(...)`
# after `pool.acquire()`) is the two-step path ADR 0087 closes, and a savepoint
# never takes a statement argument.
#
# A plain `.begin()` on a pooled connection (`conn.begin()` after
# `pool.acquire()`) issues the same deferred BEGIN, but its receiver name carries
# no signal, so the connection rules match by provenance instead: `$C.begin()`
# where `$C` is bound, in an enclosing block, by a `let` whose initializer calls
# an `acquire*` helper (or whose declared type is a connection), or is a
# function parameter whose outermost type is a connection (`SqliteConnection`,
# `PoolConnection`, `impl Acquire`, `impl Executor`, behind any `&`/`&mut`). The
# type is anchored, so `Transaction<SqliteConnection>` is not a connection. A
# savepoint is a `Transaction` and binds from none of these. These are separate
# rules because the POOL constraint above fails a rule that never binds $POOL.
# Receivers recognised: `c`, `(&mut c)`, `(&mut *c)`, `(&mut **c)`,
# `c.as_mut()`, `c.deref_mut()`. A struct field (`self.conn`) matches when a field
# of that name declared with a connection type exists in the same file.
#
# Residual boundary -- what a syntax tree cannot see, because it needs types.
# Not detected (a connection-level BEGIN passes):
#   - a connection from a helper not named `acquire*` and not annotated with its
#     type (`let c = self.checkout().await?`), or a `let` initialized from
#     another binding (`let d = c;`);
#   - a generic bound (`fn f<E: Acquire>(db: E)`), a connection wrapped in
#     another type (`Option<&mut SqliteConnection>`, `Box<SqliteConnection>`,
#     `Mutex<SqliteConnection>`), and a field on a receiver other than `self`
#     (`r.conn`);
#   - a receiver wrapped any other way than the forms above, a UFCS call
#     (`Acquire::begin(&mut *c)`), a call inside a macro argument, and a binding
#     introduced by `if let` / `while let`.
# Over-reported (a savepoint or other safe call fails):
#   - a field matched by name only: a `Transaction` field sharing its name with
#     a connection field of another struct in the same file;
#   - a name rebound in the same or a nested block (`let c = pool.acquire()..;
#     { let c = helper()..; c.begin() }`), or reused by a nested `fn`'s
#     parameter; the same name in sibling blocks does not over-report;
#   - an initializer that merely contains an `acquire*(` call somewhere
#     (`let t = (begin(..).await?, pool.acquire_count())`), since the match is
#     on the initializer's text.
# Destructuring `let` patterns and closure parameters are matched, not missed.
# A type-aware lint (clippy `disallowed_methods`) was considered and not adopted.
# It matches the resolved method path, and by the sqlx-core 0.8.6 source a
# savepoint on a `Transaction` and a `begin` on a `PoolConnection` both resolve
# to `sqlx::Acquire::begin`, so banning it would ban savepoints too. It would
# also move enforcement into lint config outside this script. (Read from the
# source, not run.)
# Each boundary above is pinned from both sides in the selftest.
conn_type='^(&\s*(\x27\w+\s*)?(mut\s+)?)*(impl\s+(\w+::)*(Acquire|Executor)\b|(\w+::)*(SqliteConnection|PoolConnection)\b)'
# One rule per receiver shape: inside a single `any`, `$C.begin()` would match the
# wrapped forms first with `$C` bound to the whole wrapper, and the provenance
# check would then fail on it.
# shellcheck disable=SC2016  # ast-grep metavariables, not shell
conn_receivers=(
	'$C.begin()'
	'(&mut $C).begin()'
	'(&mut *$C).begin()'
	'(&mut **$C).begin()'
	'$C.as_mut().begin()'
	'$C.deref_mut().begin()'
)
# shellcheck disable=SC2016  # ast-grep metavariables, not shell
field_receivers=(
	'$S.$F.begin()'
	'(&mut *$S.$F).begin()'
	'(&mut **$S.$F).begin()'
	'$S.$F.as_mut().begin()'
	'$S.$F.deref_mut().begin()'
)
# shellcheck disable=SC2016  # $C/$F/$S are ast-grep metavariables, not shell
conn_rule_template='
---
id: connection-opener-@N@
language: rust
severity: error
rule:
  all:
    - pattern: "@RECEIVER@"
    - any:
        - inside:
            kind: block
            stopBy: end
            has:
              kind: let_declaration
              all:
                - has:
                    field: pattern
                    stopBy: end
                    pattern: $C
                - any:
                    - has:
                        field: value
                        regex: "acquire\\w*\\("
                    - has:
                        field: type
                        regex: @CONN_TYPE@
        - inside:
            kind: function_item
            stopBy: end
            has:
              stopBy: end
              kind: parameter
              all:
                - has:
                    field: type
                    regex: @CONN_TYPE@
                - has:
                    field: pattern
                    stopBy: end
                    pattern: $C
'
# shellcheck disable=SC2016
field_rule_template='
---
id: field-connection-opener-@N@
language: rust
severity: error
rule:
  all:
    - pattern: "@RECEIVER@"
    - inside:
        kind: source_file
        stopBy: end
        has:
          stopBy: end
          kind: field_declaration
          all:
            - has:
                field: name
                pattern: $F
            - has:
                field: type
                regex: @CONN_TYPE@
constraints:
  S:
    regex: "^self$"
'
# shellcheck disable=SC2016  # $POOL/$RECV/$MODE are ast-grep metavariables, not shell
rule='
id: pool-opener
language: rust
severity: error
rule:
  any:
    - pattern: $POOL.begin()
    - pattern: $RECV.begin_with($$$MODE)
constraints:
  POOL:
    regex: "(?i)pool"
'
# bash 5.2 treats `&` in a substitution as the matched text; receivers hold `&mut`.
shopt -u patsub_replacement 2>/dev/null || true
for i in "${!conn_receivers[@]}"; do
	r=${conn_rule_template//@RECEIVER@/${conn_receivers[$i]}}
	r=${r//@N@/$i}
	rule+=${r//@CONN_TYPE@/"'$conn_type'"}
done
for i in "${!field_receivers[@]}"; do
	r=${field_rule_template//@RECEIVER@/${field_receivers[$i]}}
	r=${r//@N@/$i}
	rule+=${r//@CONN_TYPE@/"'$conn_type'"}
done

# Anti-vacuity, and it has to come first. A region ast-grep cannot parse becomes
# an ERROR node and yields no matches inside it -- which reads exactly like a
# clean file. tree-sitter error-recovers rather than failing, so nothing on
# stderr says so; the ERROR nodes themselves are the only signal. A valid Rust
# file has none, so any hit means either genuinely broken source or an ast-grep
# grammar that has drifted from the Rust this repo compiles.
error_nodes=$(ast-grep scan --inline-rules '
id: parse-error
language: rust
severity: error
rule: { kind: ERROR }
' "${source_files[@]}" --json=stream 2>/dev/null || true)

if [[ -n "$error_nodes" ]]; then
	echo "check-transaction-openers: ast-grep could not parse these files:" >&2
	echo "$error_nodes" | python3 -c '
import json, sys
seen = set()
for line in sys.stdin:
    if not line.strip():
        continue
    f = json.loads(line)["file"]
    if f not in seen:
        seen.add(f)
        print("  {}".format(f))
' >&2
	echo "  An unparsed region yields no matches, which would pass vacuously." >&2
	exit 2
fi

matches=$(ast-grep scan --inline-rules "$rule" "${source_files[@]}" \
	--json=stream 2>/dev/null || true)

if [[ -z "$matches" ]]; then
	echo "check-transaction-openers: OK (${#source_files[@]} files)"
	exit 0
fi

echo "check-transaction-openers: pool-level transactions opened outside voom_store::tx" >&2
echo "$matches" | python3 -c '
import json, sys
for line in sys.stdin:
    if not line.strip():
        continue
    m = json.loads(line)
    print("  {}:{}".format(m["file"], m["range"]["start"]["line"] + 1))
' >&2 2>/dev/null || echo "$matches" >&2

cat >&2 <<'MSG'

Open it with the helper that names what the transaction does:

  voom_store::tx::begin_read_then_write(&pool, "context")  reads, then writes
  voom_store::tx::begin_write_first(&pool, "context")      first statement writes
  voom_store::tx::begin_read_only(&pool, "context")        never writes
  voom_store::tx::begin_serialized_read(&pool, "context")  never writes, but must
                                                           not read a stale snapshot

The first statement executed against the handle is what decides -- including
statements inside the *_in_tx helpers the handle is passed to.

If it only reads, ask whether a concurrent writer's outcome matters. WAL readers
do not block on an in-flight writer, so a plain BEGIN can pass a guard on state
the next statement invalidates -- that is what begin_serialized_read is for.

See docs/adr/0083 and docs/adr/0086.
MSG
exit 1
