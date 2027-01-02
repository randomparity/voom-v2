# Default action: list available recipes
default:
    @just --list

# Bootstrap a fresh checkout for development
setup:
    @echo "==> Verifying Rust toolchain"
    @command -v rustup >/dev/null || { echo "Install rustup: https://rustup.rs"; exit 1; }
    rustup show active-toolchain || rustup toolchain install stable
    rustup component add clippy rustfmt
    @echo "==> Installing cargo tools (idempotent)"
    # prek is pinned to the last release whose MSRV (1.95) fits rust-toolchain.toml;
    # 0.5.x requires rustc 1.96. Raise the pin together with the toolchain channel.
    cargo install --locked cargo-audit cargo-deny prek@0.4.14 cargo-llvm-cov ast-grep@0.51.4 \
        cargo-nextest@0.9.152
    @echo "==> Verifying uv + Python 3.13"
    @command -v uv >/dev/null || { echo "Install uv: https://docs.astral.sh/uv/"; exit 1; }
    uv python install 3.13
    just setup-workflow-tools
    @echo "==> Installing git hooks"
    # Call the pinned prek cargo just installed: a newer prek earlier on PATH
    # (e.g. Homebrew's) lacks `auto-update` and would also be baked into the hook.
    "${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin/prek" install
    "${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin/prek" auto-update --cooldown-days 7
    @echo "==> Warming cargo cache"
    cargo fetch
    @echo "==> Setup complete. Try: just ci"

# Run the exact set of checks GitHub Actions runs
ci: source-checks portable-checks platform-checks
    @echo "==> All CI checks passed"

# Source guards retain both GNU and BSD coverage in CI
source-checks: check-host-paths check-host-paths-selftest check-workflows check-workflows-selftest check-test-layout \
    check-test-layout-selftest check-paused-time-db check-paused-time-db-selftest \
    check-control-plane-sqlx-dev-only check-control-plane-sqlx-dev-only-selftest \
    check-check-constraint-bypass check-check-constraint-bypass-selftest \
    check-payload-deny-unknown check-payload-deny-unknown-selftest \
    check-transaction-openers check-transaction-openers-selftest \
    check-adr-index check-adr-index-selftest acceptance-bootstrap-selftest \
    container-unit-check audit-index-selftest

# Tracked root/docs Markdown must contain portable paths, without host identifiers.
check-host-paths:
    ./scripts/check-host-paths.sh

check-host-paths-selftest:
    ./scripts/check-host-paths-selftest.sh

# Acceptance setup must fail closed and retain no registration bearer.
acceptance-bootstrap-selftest:
    python3 scripts/acceptance-bootstrap-selftest.py

# Checks whose result cannot depend on the host OS; CI runs them on Linux only
portable-checks: fmt-check test-wiring doc deny audit

# Keep platform verification on both supported CI runners
platform-checks: lint select-ffmpeg-asset-selftest film-judder-selftest \
    run-constrained-selftest constrained-recipes-selftest test

# Pin the same workflow analyzers locally and in source CI jobs
setup-workflow-tools:
    ./scripts/setup-workflow-tools.sh

check-workflows:
    ./scripts/check-workflows.sh

check-workflows-selftest:
    ./scripts/check-workflows-selftest.sh

# Individual checks (also called by `ci`)
fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

test:
    # Build every binary to completion before running any test. The integration
    # tests build worker binaries on demand via `cargo_build_package`; pre-building
    # here keeps those calls no-ops so a worker binary is never relinked while a
    # concurrently-running test execs it (ETXTBSY). Same feature set as the test run.
    cargo build --workspace --all-features --all-targets
    # nextest runs tests from every binary at once, one process per test
    # (`.config/nextest.toml`); it does not run doctests, so cargo test does.
    VOOM_TEST_PREBUILT_WORKERS=1 cargo nextest run --workspace --all-features
    cargo test --doc --workspace --all-features

# Compile-check control-plane test wiring under default features (`just test` runs all-features)
test-wiring:
    cargo check -p voom-control-plane --tests

# Light per-commit test run (default features). Prebuilds every binary so test
# helpers never relink a worker another test is executing (ETXTBSY, #586).
test-hook:
    cargo build --workspace --all-targets
    VOOM_TEST_PREBUILT_WORKERS=1 cargo nextest run --workspace --cargo-quiet \
        --status-level fail --final-status-level fail
    cargo test --doc --workspace --quiet

# Small authenticated real-media regression; requires a new retained workdir.
check-owner-publication WORKDIR MODE='chain' APPLY_DELAY='0':
    cargo build --workspace --all-features --bins
    python3 scripts/owner-publication-regression.py --workdir {{quote(WORKDIR)}} --mode {{quote(MODE)}} --apply-delay-seconds {{quote(APPLY_DELAY)}}

doc:
    RUSTDOCFLAGS="-D warnings" cargo doc \
        --workspace --all-features --no-deps --document-private-items

audit:
    env -u GIT_INDEX_FILE cargo audit --deny warnings

audit-index-selftest:
    ./scripts/audit-index-selftest.sh

deny:
    cargo deny check

# Generate workspace coverage in lcov format (consumed by SonarCloud and other readers)
coverage: (_coverage "--lcov" "--output-path" "lcov.info")

# Generate workspace coverage as a browsable HTML report
coverage-html: (_coverage "--html")

# Run the tests the way `just test` does (prebuild, then parallel nextest with the
# prebuilt workers) but instrumented, then write the report given in REPORT.
# Instrumented artifacts stay in their own target dir: cargo does not fingerprint
# the coverage wrapper, so sharing target/ would hand `just test` instrumented binaries.
_coverage +REPORT:
    #!/usr/bin/env bash
    set -euo pipefail
    export CARGO_TARGET_DIR=target/llvm-cov-target
    source <(cargo llvm-cov show-env --sh)
    cargo llvm-cov clean --workspace
    # Profiles an earlier run left beside the sources would fail the check below.
    git clean -fq -- '*.profraw'
    cargo build --workspace --all-features --all-targets
    VOOM_TEST_PREBUILT_WORKERS=1 cargo nextest run --workspace --all-features
    cargo llvm-cov report {{REPORT}}
    # A child started without LLVM_PROFILE_FILE writes its profile where it runs,
    # so its coverage is missing from the report.
    stray=$(git ls-files --others --exclude-standard -- '*.profraw')
    if [ -n "$stray" ]; then
        printf 'coverage profiles written outside the report:\n%s\n' "$stray" >&2
        exit 1
    fi

# Enforce the sibling-test layout: no inline tests in src/, every *_test.rs is linked
check-test-layout:
    ./scripts/check-test-layout.sh

# Self-test for the test-layout guard (keeps its ast-grep rules honest)
check-test-layout-selftest:
    ./scripts/check-test-layout-selftest.sh

# Guard: no test pairs tokio paused time with a real SqlitePool
check-paused-time-db:
    ./scripts/check-paused-time-db.sh

# Self-test for the paused-time guard (keeps its ast-grep patterns honest)
check-paused-time-db-selftest:
    ./scripts/check-paused-time-db-selftest.sh

# Guard: sqlx is a dev-dependency of voom-control-plane, never a normal or build dependency
check-control-plane-sqlx-dev-only:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo metadata --format-version 1 --no-deps --locked | ./scripts/check-control-plane-sqlx-dev-only.sh

check-control-plane-sqlx-dev-only-selftest:
    ./scripts/check-control-plane-sqlx-dev-only-selftest.sh

# Guard: check-constraint bypasses use the shared pinned-connection helper
check-check-constraint-bypass:
    ./scripts/check-check-constraint-bypass.sh

# Self-test for the check-constraint bypass source guard
check-check-constraint-bypass-selftest:
    ./scripts/check-check-constraint-bypass-selftest.sh

# Guard: every durable typed payload denies unknown fields (audit M4, ADR 0013)
check-payload-deny-unknown:
    ./scripts/check-payload-deny-unknown.sh

# Self-test for the payload contract guard (keeps its ast-grep rules honest)
check-payload-deny-unknown-selftest:
    ./scripts/check-payload-deny-unknown-selftest.sh

# Guard: every pool-level transaction is opened by a named voom_store::tx helper
check-transaction-openers:
    ./scripts/check-transaction-openers.sh

# Self-test for the transaction-opener guard (keeps its ast-grep rule honest)
check-transaction-openers-selftest:
    ./scripts/check-transaction-openers-selftest.sh

# Guard: every numbered ADR is listed in the ADR index and every index link exists
check-adr-index:
    ./scripts/check-adr-index.sh

# Self-test for the ADR index guard
check-adr-index-selftest:
    ./scripts/check-adr-index-selftest.sh

# List working specs past the retention window (ADR 0156); informational, never fails
stale-specs DAYS='60':
    #!/usr/bin/env bash
    set -euo pipefail
    # Needs full git history: a shallow clone makes `git log --follow` print nothing,
    # so every file is silently skipped.
    cutoff=$(( $(date +%s) - {{DAYS}} * 86400 ))
    git ls-files -z docs/workflow/specs | while IFS= read -r -d '' f; do
        # Renames are excluded so a move does not reset a spec's age.
        ts=$(git log -1 --follow --diff-filter=AM --format=%ct -- "$f")
        if [ -n "$ts" ] && [ "$ts" -lt "$cutoff" ]; then
            printf '%s %s\n' "$(date -d "@$ts" +%F 2>/dev/null || date -r "$ts" +%F)" "$f"
        fi
    done | sort

# Self-test for the ffmpeg asset selector (keeps its pattern, floor and ordering honest)
select-ffmpeg-asset-selftest:
    ./scripts/select-ffmpeg-asset-selftest.sh

# Self-test for the survey of videos with film judder (needs ffmpeg)
film-judder-selftest:
    python3 scripts/film-judder-selftest.py

# Self-test for the constrained-run wrapper (argument handling only; runs nothing)
run-constrained-selftest:
    ./scripts/run-constrained-selftest.sh

constrained-recipes-selftest:
    ./scripts/constrained-recipes-selftest.sh

# Races in this suite are found by repetition, not by a single run: issue #546
# reproduces at roughly 1 run in 8 on idle hardware, so "it passed locally"
# after one run means very little.
#
#   just test-repeat voom-node-agent delayed_acquire_replay_never_dispatches
#   just test-repeat voom-control-plane chaos_ 50

# Repeat one filtered test up to COUNT times, stopping on the first failure
test-repeat PKG FILTER COUNT='25':
    #!/usr/bin/env bash
    set -uo pipefail
    for i in $(seq 1 {{ COUNT }}); do
        if ! cargo test -p {{ PKG }} --all-features {{ FILTER }} >/dev/null 2>&1; then
            echo "FAILED on run $i of {{ COUNT }}; rerunning it with output:"
            cargo test -p {{ PKG }} --all-features {{ FILTER }}
            exit 1
        fi
        printf '\rrun %s/%s ok' "$i" "{{ COUNT }}"
    done
    echo $'\nno failure in {{ COUNT }} runs'

# The two ends of the parallelism range CI already runs, named so either can be
# reproduced on purpose. Each end has found races the other missed, so try both
# before concluding a test is not flaky.

# Run the suite serialized, as the serial-tests CI job does
test-serial *ARGS:
    cargo test --workspace --all-features {{ ARGS }} -- --test-threads=1

# Run the suite at this host's default parallelism, as the test job does
test-parallel *ARGS:
    cargo nextest run --workspace --all-features {{ ARGS }}

# Exercise disk exhaustion on a private capped Linux tmpfs.
test-enospc:
    cargo build --locked -p voom-backup-worker
    bash scripts/test-enospc.sh

# Reach for `test-repeat` first: constraints did not separate the cells for the
# one race measured so far, and this is for what repetition cannot reach
# (memory pressure, slow storage). See `scripts/run-constrained.sh --help`.

# Run the workspace suite under runner-like limits (Linux cgroup v2 only)
test-constrained *LIMITS:
    ./scripts/run-constrained.sh {{ LIMITS }} -- just test

# Run the opt-in stress harness under explicit resource limits
stress-constrained *LIMITS:
    ./scripts/run-constrained.sh {{ LIMITS }} -- just stress

# Run both ignored 100,000-location scan diagnostics
scan-session-scale:
    cargo test -p voom-control-plane --test flows scan_session_scale:: -- --ignored --nocapture

# Run the scan diagnostics under explicit resource limits
scan-session-scale-constrained *LIMITS:
    ./scripts/run-constrained.sh {{ LIMITS }} -- just scan-session-scale

# Run the CLI binary
run *ARGS:
    cargo run -p voom-cli -- {{ARGS}}

# Run version + init + health end-to-end against an ephemeral on-disk DB
smoke:
    #!/usr/bin/env bash
    set -euo pipefail
    workdir=$(mktemp -d -t voom-smoke.XXXXXX)
    db="$workdir/voom.db"
    missing="$workdir/never-created.db"
    url="sqlite://$db"
    missing_url="sqlite://$missing"
    trap 'rm -rf "$workdir"' EXIT

    # Helper: run an expected-failing voom command, capturing stdout + exit code
    # separately so `set -o pipefail` doesn't trip the script on the deliberate
    # non-zero CLI exit code.
    expect_fail() {
        local expected_code="$1"; shift
        local expected_err_code="$1"; shift
        set +e
        local out
        out=$("$@")
        local rc=$?
        set -e
        if [[ "$rc" -ne "$expected_code" ]]; then
            echo "expected CLI exit code $expected_code, got $rc"
            echo "stdout: $out"
            return 1
        fi
        echo "$out" | jq -e --arg code "$expected_err_code" \
            '.status == "error" and .error.code == $code' >/dev/null
    }

    # version: no DB touch
    cargo run -q -p voom-cli -- --database-url "$url" version | jq -e '.status == "ok"'

    # health on missing file: must exit 2 with DB_UNREACHABLE AND leave the
    # filesystem untouched (no file, no parent dir creation).
    expect_fail 2 DB_UNREACHABLE \
        cargo run -q -p voom-cli -- --database-url "$missing_url" health
    test ! -e "$missing" || { echo "health created a file at $missing"; exit 1; }

    # init: creates the DB and applies migrations (idempotent)
    cargo run -q -p voom-cli -- --database-url "$url" init | \
        jq -e '.status == "ok" and .data.already_initialized == false' >/dev/null
    cargo run -q -p voom-cli -- --database-url "$url" init | \
        jq -e '.status == "ok" and .data.already_initialized == true' >/dev/null

    # health after init: ok
    cargo run -q -p voom-cli -- --database-url "$url" health | \
        jq -e '.status == "ok" and .data.db.status == "current"' >/dev/null

    echo "==> smoke OK"

# Remove build artifacts
clean:
    cargo clean

# Run deterministic Chaos Librarian E2E tests. Not part of default `just ci`.
chaos-e2e-ci:
    python3 ./scripts/chaos-e2e-bounded.py heavy -- just _chaos-e2e-ci

[private]
_chaos-e2e-ci:
    cd third_party/chaos-librarian && uv sync --locked
    cargo build -p voom-cli -p voom-api -p voom-node-agent -p voom-scan-worker -p voom-hash-worker -p voom-ffprobe-worker -p voom-verify-artifact-worker -p voom-ffmpeg-worker -p voom-mkvtoolnix-worker
    cargo test -p voom-cli --test e2e chaos_librarian_e2e:: -- --ignored --nocapture

# Run a short local-only Chaos Librarian wall-clock churn scenario.
chaos-e2e-local:
    ./scripts/chaos-e2e-local.sh

# Exercise the local Chaos Librarian shell harness with faked external tools.
chaos-e2e-local-script-test:
    ./scripts/test-chaos-e2e-local.sh

# Verify bounded lifecycle, retention, publication and workflow contracts.
chaos-e2e-bounded-selftest:
    python3 ./scripts/test-chaos-e2e-bounded.py

# Run an extended local-only Chaos Librarian wall-clock soak.
chaos-e2e-soak:
    CHAOS_DURATION=${CHAOS_DURATION:-2h} CHAOS_SPEED=${CHAOS_SPEED:-10x} CHAOS_MAX_SECONDS=${CHAOS_MAX_SECONDS:-7500} CHAOS_SEED=${CHAOS_SEED:-248} CHAOS_LANE=${CHAOS_LANE:-adversarial-media} ./scripts/chaos-e2e-local.sh

# Run the opt-in Toxiproxy network-resilience suite (server from PATH). Not part of `just ci`.
net-resilience *ARGS:
    ./scripts/net-resilience.sh {{ARGS}}

# Hermetic net-resilience run: download + SHA256-verify the pinned toxiproxy-server. Used by CI.
net-resilience-ci *ARGS:
    NET_RESILIENCE_DOWNLOAD=1 ./scripts/net-resilience.sh {{ARGS}}

# Run the opt-in multi-node ticket-conservation stress harness. Not part of `just ci`.
stress:
    #!/usr/bin/env bash
    set -euo pipefail
    process_crash_percent="${VOOM_STRESS_PROCESS_CRASH_PERCENT:-0}"
    if [[ "$process_crash_percent" =~ ^\+?[0-9]+$ && ! "$process_crash_percent" =~ ^\+?0+$ ]]; then
        cargo build -p voom-fakes --bin chaos-worker --all-features
        export VOOM_TEST_PREBUILT_WORKERS=1
    fi
    cargo test -p voom-fakes --lib distributed_stress_conserves_every_ticket -- --ignored --nocapture

# Build the pinned PCM-capable image in the selected local engine.
container-build ENGINE='docker' SOURCES='':
    ./containers/ffmpeg/build.sh {{quote(ENGINE)}} {{quote(SOURCES)}}

# Fetch or re-verify the pinned FFmpeg inputs in an existing directory.
container-sources DIR:
    ./containers/ffmpeg/fetch-sources.sh {{quote(DIR)}}

# Prove actual mux representation, decoded samples and software codecs.
container-check ENGINE IMAGE:
    python3 containers/ffmpeg/verify_pcm.py --engine {{quote(ENGINE)}} --image {{quote(IMAGE)}}

# Portable configuration and caller-identity checks; no container engine required.
container-unit-check:
    bash -n containers/ffmpeg/build.sh
    bash -n containers/ffmpeg/fetch-sources.sh
    ./target/workflow-tools/shellcheck containers/ffmpeg/build.sh containers/ffmpeg/fetch-sources.sh
    python3 -m unittest discover -s containers/ffmpeg -p '*_test.py'

# Real launcher streams, mounts, ownership and cancellation on the selected engine.
container-runtime-check ENGINE IMAGE:
    python3 containers/ffmpeg/runtime_integration_test.py --engine {{quote(ENGINE)}} --image {{quote(IMAGE)}}

# Required PCM media arm; absence of engine/image/capability is a failure.
container-worker-check ENGINE IMAGE:
    python3 containers/ffmpeg/worker_check.py --engine {{quote(ENGINE)}} --image {{quote(IMAGE)}}

# Required authenticated copied-packet preservation and native rejection proof.
copied-audio-check ENGINE IMAGE DESKTOP='':
    cargo build --workspace --all-features --bins
    python3 scripts/copied-audio-regression.py --engine {{quote(ENGINE)}} --image {{quote(IMAGE)}} --desktop {{quote(DESKTOP)}}

# Required generated audio CLI/control-plane/owner-node acceptance; no optional skips.
audio-acceptance ENGINE IMAGE WORKDIR='' DESKTOP='':
    cargo build --workspace --all-features --bins
    python3 crates/voom-cli/tests/support/real_owner_audio.py --engine {{quote(ENGINE)}} --image {{quote(IMAGE)}} --desktop {{quote(DESKTOP)}} {{if WORKDIR == '' { '' } else { '--workdir ' + quote(WORKDIR) }}}
