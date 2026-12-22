#!/usr/bin/env bash
# Exercise the production metadata filter without changing workspace manifests.
set -euo pipefail

script_dir=$(cd "$(dirname "$0")" && pwd)
check="$script_dir/check-control-plane-sqlx-dev-only.sh"

expect_exit() {
	local want=$1 label=$2 metadata=$3 got=0 output
	output=$(printf '%s\n' "$metadata" | "$check" 2>&1) || got=$?
	if [[ $got -ne $want ]]; then
		printf 'FAIL: %s: expected exit %s, got %s\n%s\n' "$label" "$want" "$got" "$output" >&2
		exit 1
	fi
}

expect_exit 0 dev-only '{"packages":[{"name":"voom-control-plane","dependencies":[
 {"name":"sqlx","kind":"dev"},{"name":"sqlx-core","kind":"dev"},
 {"name":"tokio","kind":null}]}]}'
expect_exit 1 normal-sqlx '{"packages":[{"name":"voom-control-plane","dependencies":[
 {"name":"sqlx","kind":null}]}]}'
expect_exit 1 build-sqlx-prefix '{"packages":[{"name":"voom-control-plane","dependencies":[
 {"name":"sqlx-core","kind":"build"}]}]}'
expect_exit 1 missing-package '{"packages":[]}'
expect_exit 1 duplicate-package '{"packages":[
 {"name":"voom-control-plane","dependencies":[]},
 {"name":"voom-control-plane","dependencies":[]}]}'
expect_exit 1 invalid-json '{'

echo 'check-control-plane-sqlx-dev-only-selftest: OK'
