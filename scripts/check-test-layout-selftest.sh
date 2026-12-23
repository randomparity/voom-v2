#!/usr/bin/env bash
# Self-test for check-test-layout.sh. Lays out fixture crates in a throwaway
# tree, runs the real check there, and asserts its exit code per case.
# Wired into `just source-checks` so the check's ast-grep rules cannot silently rot.

set -euo pipefail

script_dir=$(cd "$(dirname "$0")" && pwd)
check="$script_dir/check-test-layout.sh"

failures=0
work=""

# Start a fresh fixture tree; files are added with `put`.
new_case() {
	work=$(mktemp -d)
	mkdir -p "$work/crates/x/src"
}

#   put <relative-path> <file-contents>
put() {
	mkdir -p "$work/$(dirname "$1")"
	printf '%s\n' "$2" >"$work/$1"
}

#   expect_exit <expected-code> <case-name>
expect_exit() {
	local want="$1" name="$2" got=0
	(cd "$work" && "$check" >/dev/null 2>&1) || got=$?
	rm -rf "$work"
	if [[ "$got" -ne "$want" ]]; then
		echo "FAIL: $name — expected exit $want, got $got" >&2
		failures=$((failures + 1))
	fi
}

linked='#[cfg(test)]
#[path = "a_test.rs"]
mod tests;'

# --- Violations (exit 1) ---
new_case
put crates/x/src/lib.rs '#[cfg(test)]
mod tests;'
put crates/x/src/tests.rs 'fn t() {}'
expect_exit 1 "bare cfg(test) mod tests; loading tests.rs"

new_case
put crates/x/src/lib.rs '#[cfg(test)]
pub(crate) mod fixtures;'
put crates/x/src/fixtures.rs 'fn t() {}'
expect_exit 1 "visibility-qualified test-gated mod without a test file"

new_case
put crates/x/src/lib.rs '#[cfg(test)]
pub(crate) mod tests {
    fn t() {}
}'
expect_exit 1 "visibility-qualified inline test module"

new_case
put crates/x/src/lib.rs '#[cfg(test)]
mod tests {
    fn t() {}
}'
expect_exit 1 "inline test module"

new_case
put crates/x/src/a.rs '#[cfg(test)]
#[path = "a_tests.rs"]
mod tests;'
put crates/x/src/a_tests.rs 'fn t() {}'
expect_exit 1 "path to a file not named _test.rs"

new_case
put crates/x/src/a.rs 'mod helper;'
put crates/x/src/a_test.rs 'fn t() {}'
expect_exit 1 "_test.rs whose sibling has only an unrelated bare mod"

new_case
put crates/x/src/a.rs '#[path = "a_test.rs"]
mod tests;'
put crates/x/src/a_test.rs 'fn t() {}'
expect_exit 1 "_test.rs linked without a test gate"

new_case
put crates/x/src/lib.rs '#[cfg(test)]
mod shim;'
put crates/x/src/shim.rs "${linked/a_test/shim_test}"
put crates/x/src/shim_test.rs 'fn t() {}'
put sonar-project.properties 'sonar.test.inclusions=crates/**/src/**/*_test.rs'
expect_exit 1 "shim with a sibling test but not listed in Sonar test inclusions"

new_case
put crates/x/src/lib.rs '#[cfg(test)]
mod shim;'
put crates/x/src/shim.rs 'fn t() {}'
put sonar-project.properties 'sonar.test.inclusions=crates/x/src/shim.rs'
expect_exit 1 "listed shim without a sibling _test.rs"

new_case
put crates/x/src/lib.rs 'mod tests;'
put crates/x/src/tests.rs '#![cfg(test)]
fn t() {}'
expect_exit 1 "file gated from inside by #![cfg(test)]"

new_case
put crates/x/src/a.rs 'mod plain;'
put bin/ast-grep '#!/bin/sh
exit 1'
chmod +x "$work/bin/ast-grep"
PATH="$work/bin:$PATH" expect_exit 2 "ast-grep fails without output"

# --- Clean (exit 0) ---
new_case
put crates/x/src/a.rs "$linked"
put crates/x/src/a_test.rs 'fn t() {}'
expect_exit 0 "linked sibling test"

new_case
put crates/x/src/a.rs '#[cfg(test)]
/// Unit tests.
#[path = "a_test.rs"]
pub(super) mod tests;'
put crates/x/src/a_test.rs 'fn t() {}'
expect_exit 0 "pub(super) sibling link with an interleaved doc comment"

new_case
put crates/x/src/a.rs '#[cfg(all(test, target_os = "linux"))]
#[path = "a_test.rs"]
mod tests;'
put crates/x/src/a_test.rs 'fn t() {}'
expect_exit 0 "platform-gated sibling link"

new_case
put crates/x/src/lib.rs '#[cfg(test)]
pub(crate) mod commit_test_support;'
put crates/x/src/commit_test_support.rs 'fn t() {}'
expect_exit 0 "named _test_support helper"

new_case
put crates/x/src/lib.rs '#[cfg(test)]
mod shim;'
put crates/x/src/shim.rs "${linked/a_test/shim_test}"
put crates/x/src/shim_test.rs 'fn t() {}'
put sonar-project.properties 'sonar.test.inclusions=crates/**/src/**/*_test.rs,crates/x/src/shim.rs'
expect_exit 0 "listed shim declared in lib.rs"

new_case
put crates/x/src/foo.rs '#[cfg(test)]
mod shim;'
put crates/x/src/foo/shim.rs "${linked/a_test/shim_test}"
put crates/x/src/foo/shim_test.rs 'fn t() {}'
put sonar-project.properties 'sonar.test.inclusions=crates/x/src/foo/shim.rs'
expect_exit 0 "listed shim declared in a non-mod.rs file"

new_case
put crates/x/src/lib.rs 'mod plain;
#[cfg(not(test))]
mod real;
#[cfg(any(test, feature = "test"))]
pub mod clock_test_support;
pub mod inline {
    fn f() {}
}'
expect_exit 0 "ungated, not(test) and any(test, feature) modules"

# Many links: a lookup must read its whole input, or a reader that stops at
# the first match kills the writer with SIGPIPE under pipefail (exit 141).
new_case
i=0
while [[ "$i" -lt 1500 ]]; do
	printf '#[cfg(test)]\n#[path = "m%d_test.rs"]\nmod tests;\n' "$i" >"$work/crates/x/src/m$i.rs"
	: >"$work/crates/x/src/m${i}_test.rs"
	i=$((i + 1))
done
expect_exit 0 "1500 linked sibling tests"

if [[ "$failures" -gt 0 ]]; then
	echo "check-test-layout-selftest: $failures case(s) failed." >&2
	exit 1
fi

echo "check-test-layout-selftest: OK"
