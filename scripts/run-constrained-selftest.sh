#!/usr/bin/env bash
# Self-test for run-constrained.sh.
#
# Exercises argument handling through --print-plan and device discovery with
# command doubles. Needs no systemd, cgroup delegation, or privileges.
#
# The platform gate itself is deliberately not asserted here: it depends on the
# host, and a test that only passes on one OS would be a false guard on the
# other.

set -uo pipefail

script="$(dirname "$0")/run-constrained.sh"
failures=0

# Run the script under a wall-clock bound where one is available. An option
# parser that stops consuming its input loops forever rather than exiting, and
# a self-test that hangs takes CI down with it instead of reporting a failure --
# which is exactly what a mutation of the `--cpus` arity check did while this
# was being written. macOS has no `timeout` in a default install, so the bound
# is best-effort: on that path the test still asserts, it just cannot bound.
if command -v timeout >/dev/null; then
	bounded() { timeout 10 "$@"; }
else
	bounded() { "$@"; }
fi

fail() {
	echo "FAIL: $1" >&2
	failures=$((failures + 1))
}

# Assert a `key<TAB>value` line is present in the plan.
expect_field() {
	local label=$1 field=$2 want=$3
	shift 3
	local plan got
	plan=$(bounded "$script" --print-plan "$@" 2>/dev/null)
	got=$(printf '%s\n' "$plan" | awk -F'\t' -v k="$field" '$1 == k {print $2}')
	[ "$got" = "$want" ] || fail "$label: expected $field=$want, got '${got:-<missing>}'"
}

expect_status() {
	local label=$1 want=$2
	shift 2
	bounded "$script" "$@" >/dev/null 2>&1
	local got=$?
	[ "$got" -eq "$want" ] || fail "$label: expected exit $want, got $got"
}

expect_stderr() {
	local label=$1 pattern=$2
	shift 2
	local err
	err=$(bounded "$script" "$@" 2>&1 >/dev/null)
	case $err in
	*"$pattern"*) ;;
	*) fail "$label: stderr did not mention '$pattern'; got: $err" ;;
	esac
}

# Defaults describe a GitHub-hosted ubuntu-latest runner.
expect_field "default cpus" cpus 0-3 -- cargo test
expect_field "default cpu count" cpu-count 4 -- cargo test
expect_field "default memory" memory 16G -- cargo test
expect_field "write cap off by default" write-bps unthrottled -- cargo test
expect_field "no competing load by default" load 0 -- cargo test

# Overrides land.
expect_field "cpus override" cpus 0-1 --cpus 0-1 -- cargo test
expect_field "memory override" memory 2G --memory 2G -- cargo test
expect_field "write cap override" write-bps 40M --write-bps 40M -- cargo test
expect_field "load override" load 3 --load 3 -- cargo test

# cpu-count counts individual cpus, not list entries. A --load of N spawns
# N loops per cpu, so a miscount silently changes how much contention a
# reproduction actually applied.
expect_field "range is counted per cpu" cpu-count 4 --cpus 0-3 -- cargo test
expect_field "comma list is counted per cpu" cpu-count 2 --cpus 0,5 -- cargo test
expect_field "mixed list is counted per cpu" cpu-count 3 --cpus 0-1,4 -- cargo test
expect_field "single cpu" cpu-count 1 --cpus 7 -- cargo test

# The command survives the -- separator intact, including its own flags.
expect_field "command passes through" command "cargo test -- --test-threads=1" \
	-- cargo test -- --test-threads=1

# Rejections. An inverted range must not reach the plan: the expansion runs
# inside a command substitution, where an exit would end only the subshell and
# leave a rejected input reported as success.
expect_status "inverted range is rejected" 2 --cpus 3-1 --print-plan -- echo hi
expect_stderr "inverted range says why" "inverted cpu range" --cpus 3-1 --print-plan -- echo hi
expect_status "non-numeric load is rejected" 2 --load x --print-plan -- echo hi
expect_status "negative load is rejected" 2 --load -1 --print-plan -- echo hi
expect_status "non-numeric cpus are rejected" 2 --cpus all --print-plan -- echo hi
expect_status "unknown option is rejected" 2 --bogus --print-plan -- echo hi
expect_status "missing command is rejected" 2 --print-plan --
expect_status "missing command without -- is rejected" 2 --print-plan
expect_status "option without its value is rejected" 2 --cpus
expect_stderr "missing command says how" "separate it with --" --print-plan --

# --help is not an error.
expect_status "help exits 0" 0 --help

# Exercise the execution path without depending on Linux, a block device, or
# cgroup delegation. The platform/device probes and final exec are doubled;
# exec captures arguments instead of launching anything. BASH_ENV confines these
# functions to the child Bash, including the one block-file predicate.
fixtures=$(mktemp -d) || exit 1
trap 'rm -rf "$fixtures"' EXIT
cat > "$fixtures/environment" <<'MOCKS' || exit 1
uname() { echo Linux; }
stat() { echo cgroup2fs; }
cat() { echo 'memory io'; }
findmnt() {
	echo findmnt >> "$MOCK_CALLS"
	printf '%s\n' "$MOCK_SOURCE"
	return "${MOCK_SOURCE_FAIL:-0}"
}
lsblk() {
	printf '%s\n' "$*" >> "$MOCK_CALLS"
	[ "${MOCK_LOOKUP_FAIL:-0}" -eq 0 ] || return 1
	[ "$3" = "$MOCK_OPERAND" ] || return 1
	# A whole disk can have children: omitting -d must not select a child's
	# PKNAME as if it were the source's own parent.
	case $* in
	'-dno PKNAME '*) printf '%s\n' "$MOCK_PARENT" ;;
	*) printf '%s\n' "$MOCK_PARENT" "$MOCK_CHILD_PARENT" ;;
	esac
}
[() {
	if [[ ${1:-} == -b ]]; then
		[[ $2 == /dev/fixture-disk || $2 == /dev/fixture-part || $2 == /dev/fixture-override ]]
	else
		builtin [ "$@"
	fi
}
systemd-run() { :; }
taskset() { :; }
exec() { printf '%s\n' "$@"; }
MOCKS

device_case() {
	local label=$1 source=$2 parent=$3 want_status=$4 want_device=$5
	shift 5
	local output status
	: > "$fixtures/calls" || exit 1
	output=$(BASH_ENV="$fixtures/environment" MOCK_SOURCE="$source" \
		MOCK_CALLS="$fixtures/calls" MOCK_PARENT="$parent" MOCK_CHILD_PARENT=wrong-child \
		MOCK_OPERAND="${MOCK_EXPECT_OPERAND:-$source}" \
		bounded "$script" --write-bps 40M "$@" -- echo constrained 2>"$fixtures/error")
	status=$?
	if [ "${1:-}" = --device ]; then
		[ ! -s "$fixtures/calls" ] || fail "$label: override performed discovery"
	fi
	[ "$status" -eq "$want_status" ] || fail "$label: expected exit $want_status, got $status"
	if [ "$want_status" -eq 0 ]; then
		printf '%s\n' "$output" | grep -Fx "IOWriteBandwidthMax=$want_device 40M" >/dev/null ||
			fail "$label: write cap did not reach the selected device"
		printf '%s\n' "$output" | grep -Fx 'MemoryMax=16G' >/dev/null ||
			fail "$label: memory cap lost"
		printf '%s\n' "$output" | grep -Fx '0-3' >/dev/null ||
			fail "$label: cpu affinity lost"
		printf '%s\n' "$output" | grep -Fx 'constrained' >/dev/null ||
			fail "$label: command lost"
	else
		[ -z "$output" ] || fail "$label: rejected device reached systemd-run"
	fi
}

device_case 'whole disk without parent' /dev/fixture-disk '' 0 /dev/fixture-disk
device_case 'partition selects parent' /dev/fixture-part fixture-disk 0 /dev/fixture-disk
MOCK_EXPECT_OPERAND=/dev/fixture-part device_case 'subvolume selects parent' \
	'/dev/fixture-part[/home]' fixture-disk 0 /dev/fixture-disk
device_case 'explicit device skips discovery' '' '' 0 /dev/fixture-override \
	--device /dev/fixture-override
device_case 'unresolved source is rejected' '' '' 2 ''
device_case 'non-block source is rejected' overlay '' 2 ''
device_case 'non-block override is rejected' '' '' 2 '' --device /dev/missing
MOCK_LOOKUP_FAIL=1 device_case 'failed parent probe is rejected' /dev/fixture-part '' 2 ''
MOCK_SOURCE_FAIL=1 device_case 'failed source probe is rejected' /dev/fixture-disk '' 2 ''

# --load must reap its busy loops on every exit path (docs/debt/0006). The
# platform probes stay doubled, but taskset and systemd-run run the real
# command so the loops genuinely spin; taskset records each pid it starts
# (it execs, so the pid is the process the script tracks) and the case then
# probes those exact pids rather than matching command lines host-wide, which
# would trip over a concurrent run.
cat > "$fixtures/load-environment" <<'MOCKS' || exit 1
uname() { echo Linux; }
stat() { echo cgroup2fs; }
cat() { echo 'memory io'; }
systemd-run() {
	while [ "$1" != -- ]; do shift; done
	shift
	"$@"
}
taskset() {
	shift 2
	exec sh -c 'echo "$$ $*" >> "$MOCK_PIDS"; exec "$@"' sh "$@"
}
MOCKS

# The script reaps its loops as soon as the command returns, and a loop only
# records its pid once the scheduler runs it. A command that returns at once
# would race that record, so the fast cases run through this wrapper: it waits
# (bounded) for N loop records, then runs the real command. A loop that never
# starts still fails the assertion that follows, just without the race.
cat > "$fixtures/await-loops" <<'AWAIT' || exit 1
#!/bin/sh
want=$1
shift
tries=0
while [ "$(grep -c -- 'while :' "$MOCK_PIDS")" -lt "$want" ] && [ "$tries" -lt 100 ]; do
	sleep 0.1
	tries=$((tries + 1))
done
exec "$@"
AWAIT
chmod +x "$fixtures/await-loops" || exit 1

alive_hogs() {
	local pid cmd count=0
	while read -r pid cmd; do
		case $cmd in
		*'while :'*) kill -0 "$pid" 2>/dev/null && count=$((count + 1)) ;;
		esac
	done < "$fixtures/pids"
	echo "$count"
}

recorded() { grep -c -- "$1" "$fixtures/pids"; }

load_case() {
	local label=$1 want_status=$2
	shift 2
	: > "$fixtures/pids" || exit 1
	BASH_ENV="$fixtures/load-environment" MOCK_PIDS="$fixtures/pids" \
		bounded "$script" --cpus 0-1 --load 1 -- "$fixtures/await-loops" 2 "$@" >/dev/null 2>&1
	local status=$?
	[ "$status" -eq "$want_status" ] || fail "$label: expected exit $want_status, got $status"
	[ "$(recorded 'while :')" -eq 2 ] || fail "$label: expected 2 competing loops to start"
	[ "$(alive_hogs)" -eq 0 ] || fail "$label: competing loops survived the command"
}

load_case 'load loops are reaped after success' 0 true
load_case 'load loops are reaped after failure' 7 sh -c 'exit 7'

# In POSIX mode a second `wait` for a finished job fails with 127.
printf '%s\n' ". $(printf %q "$fixtures/load-environment")" 'set -o posix' \
	> "$fixtures/posix-environment" || exit 1
: > "$fixtures/pids" || exit 1
BASH_ENV="$fixtures/posix-environment" MOCK_PIDS="$fixtures/pids" \
	bounded "$script" --cpus 0 --load 1 -- "$fixtures/await-loops" 1 sh -c 'exit 7' >/dev/null 2>&1
status=$?
[ "$status" -eq 7 ] || fail "POSIX mode: expected exit 7, got $status"

# The command keeps its stdin when the script stays resident.
: > "$fixtures/pids" || exit 1
got=$(echo piped | BASH_ENV="$fixtures/load-environment" MOCK_PIDS="$fixtures/pids" \
	bounded "$script" --cpus 0 --load 1 -- "$fixtures/await-loops" 1 cat 2>/dev/null)
[ "$got" = piped ] || fail "stdin did not reach the command under --load: '$got'"
[ "$(recorded 'while :')" -eq 1 ] || fail "stdin case: expected 1 competing loop to start"
[ "$(alive_hogs)" -eq 0 ] || fail "stdin case: competing loops survived"

# An interrupted run must stop the command and still reap the loops. Job
# control keeps the background launch from inheriting an ignored SIGINT, which
# the script could not trap.
signal_case() {
	local signal=$1 want_status=$2 environment=${3:-load-environment} pid status tries=0
	: > "$fixtures/pids" || exit 1
	set -m
	env BASH_ENV="$fixtures/$environment" MOCK_PIDS="$fixtures/pids" \
		FIXTURE_LOAD_ENVIRONMENT="$fixtures/load-environment" \
		"$script" --cpus 0-1 --load 1 -- sleep 30 >/dev/null 2>&1 &
	pid=$!
	set +m
	while { [ "$(recorded 'sleep 30')" -lt 1 ] || [ "$(recorded 'while :')" -lt 2 ]; } &&
		[ "$tries" -lt 100 ]; do
		sleep 0.1
		tries=$((tries + 1))
	done
	[ "$(recorded 'while :')" -eq 2 ] || fail "$signal: expected 2 competing loops to start"
	[ "$(recorded 'sleep 30')" -ge 1 ] || fail "$signal: wrapped command never started"
	kill "-$signal" "$pid"
	wait "$pid"
	status=$?
	[ "$status" -eq "$want_status" ] || fail "$signal: expected exit $want_status, got $status"
	[ "$(alive_hogs)" -eq 0 ] || fail "$signal: competing loops survived the interrupt"
	local sleeper
	sleeper=$(grep -- 'sleep 30' "$fixtures/pids" | cut -d' ' -f1)
	! kill -0 "$sleeper" 2>/dev/null || fail "$signal: wrapped command survived the interrupt"
}

signal_case TERM 143
signal_case INT 143
signal_case HUP 143
signal_case QUIT 143

# The command may be gone before the script checks for it. Holding the trap
# until the forwarded TERM has ended the command forces that order, in which the
# script once returned the interrupted `wait` status (HUP: 129) instead.
cat > "$fixtures/slow-trap-environment" <<'MOCKS' || exit 1
. "$FIXTURE_LOAD_ENVIRONMENT"
kill() {
	builtin kill "$@" || return
	[ "$1" != -TERM ] || while builtin kill -0 "$2" 2>/dev/null; do sleep 0.1; done
}
MOCKS
signal_case INT 143 slow-trap-environment
signal_case HUP 143 slow-trap-environment
signal_case QUIT 143 slow-trap-environment

# A signal after the loops start but before the forwarding trap exists must
# still reap them. Without the early trap the outcome depends on the bash
# version: QUIT is ignored or skips the EXIT trap, and INT and HUP exit 130 and
# 129. Handlers run only between the shell's own commands, so the `[ -b ]`
# device check is doubled to spin in-shell until released, which holds the
# script inside the window. The findmnt and lsblk substitutions are not covered.
cat > "$fixtures/discovery-environment" <<'MOCKS' || exit 1
. "$FIXTURE_LOAD_ENVIRONMENT"
[() {
	if [[ ${1:-} == -b ]]; then
		: > "$MOCK_DISCOVERY"
		until builtin [ -e "$MOCK_DISCOVERY.release" ] || builtin [ "$SECONDS" -gt 20 ]; do :; done
	else
		builtin [ "$@"
	fi
}
MOCKS

early_signal_case() {
	local signal=$1 pid status tries=0
	: > "$fixtures/pids" || exit 1
	rm -f "$fixtures/discovery" "$fixtures/discovery.release"
	set -m
	env BASH_ENV="$fixtures/discovery-environment" MOCK_PIDS="$fixtures/pids" \
		FIXTURE_LOAD_ENVIRONMENT="$fixtures/load-environment" \
		MOCK_DISCOVERY="$fixtures/discovery" \
		"$script" --cpus 0-1 --load 1 --write-bps 40M --device /dev/null \
		-- sleep 30 >/dev/null 2>&1 &
	pid=$!
	set +m
	while [ ! -e "$fixtures/discovery" ] && [ "$tries" -lt 100 ]; do
		sleep 0.1
		tries=$((tries + 1))
	done
	[ -e "$fixtures/discovery" ] || fail "early $signal: script never reached the device check"
	tries=0
	while [ "$(recorded 'while :')" -lt 2 ] && [ "$tries" -lt 100 ]; do
		sleep 0.1
		tries=$((tries + 1))
	done
	[ "$(recorded 'while :')" -eq 2 ] || fail "early $signal: expected 2 competing loops"
	kill "-$signal" "$pid"
	: > "$fixtures/discovery.release"
	wait "$pid"
	status=$?
	[ "$status" -eq 143 ] || fail "early $signal: expected exit 143, got $status"
	[ "$(alive_hogs)" -eq 0 ] || fail "early $signal: competing loops survived"
}

early_signal_case TERM
early_signal_case INT
early_signal_case HUP
early_signal_case QUIT

# A failed allocator must stop before constructing fixture paths. The double
# supplies a contained path even on failure, so this probe remains safe if the
# guard is removed during mutation testing.
cat > "$fixtures/fail-mktemp" <<'MOCK_TEMP' || exit 1
mktemp() { printf '%s\n' "$FAILED_TEMP_ROOT"; return 1; }
trap() { exit 97; }
MOCK_TEMP
BASH_ENV="$fixtures/fail-mktemp" FAILED_TEMP_ROOT="$fixtures/failed-setup" \
	bounded "$0" > "$fixtures/setup-output" 2>&1
[ "$?" -eq 1 ] || fail "failed fixture allocation was not rejected"
[ ! -e "$fixtures/failed-setup" ] || fail "failed allocation reached fixture writes"

if [ "$failures" -gt 0 ]; then
	echo "run-constrained-selftest: $failures failure(s)" >&2
	exit 1
fi
echo "run-constrained-selftest: all checks passed"
