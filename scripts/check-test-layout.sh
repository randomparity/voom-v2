#!/usr/bin/env bash
# Enforce the sibling-test layout convention.
#
# A *test gate* is an attribute `#[cfg(test)]` or `#[cfg(all(.., test, ..))]`.
# Fails if, under crates/*/src/:
#   1. A test-gated inline module `mod NAME { ... }` exists (any visibility).
#   2. A *_test.rs file lacks a test-gated `#[path = "<basename>_test.rs"] mod NAME;`
#      declaration in its sibling source file.
#   3. A test-gated `mod NAME;` loads anything other than
#        - a `#[path]` file named *_test.rs or *_test_support.rs,
#        - a module named *_test_support, or
#        - a shim: a module file (resolved by Rust's rules) that has its own
#          sibling <stem>_test.rs and is listed in sonar.test.inclusions.
#      A file gated from inside by `#![cfg(test)]` must itself be named
#      *_test.rs or *_test_support.rs.
#
# Uses ast-grep rules (not ripgrep) so the check operates on real Rust syntax
# items and cannot be fooled by comments, string literals, or attributes of a
# neighbouring item. An attribute binds to a module only within the contiguous
# run of attributes and comments directly above it.
#
# See docs/adr/0004-sibling-unit-tests.md and
# docs/workflow/specs/2026-12-07-test-layout-bypass-design.md.

set -euo pipefail

if ! command -v ast-grep >/dev/null; then
	echo "check-test-layout: ast-grep is required. Run 'just setup' to install." >&2
	exit 2
fi

sonar_properties=sonar-project.properties

rule_head='language: rust
severity: error
utils:
  attr-run:
    any: [ { kind: attribute_item }, { kind: line_comment }, { kind: block_comment } ]
  test-gated:
    follows:
      kind: attribute_item
      regex: "^#\\[cfg\\((test|all\\((.*, *)?test *(,.*)?\\))\\)\\]$"
      stopBy: { not: { matches: attr-run } }'

rules="id: inline-test-mod
message: \"\$NAME\"
$rule_head
rule:
  kind: mod_item
  has: { field: name, pattern: \$NAME }
  all:
    - has: { kind: declaration_list }
    - matches: test-gated
---
id: test-mod
message: \"\$NAME\"
$rule_head
rule:
  kind: mod_item
  has: { field: name, pattern: \$NAME }
  all:
    - not: { has: { kind: declaration_list } }
    - matches: test-gated
---
id: test-mod-path
message: \"\$P\"
$rule_head
rule:
  kind: mod_item
  all:
    - not: { has: { kind: declaration_list } }
    - matches: test-gated
    - follows:
        pattern: '#[path = \$P]'
        stopBy: { not: { matches: attr-run } }
---
id: inner-test-gate
message: gate
language: rust
severity: error
rule:
  kind: inner_attribute_item
  regex: \"^#!\\\\[cfg\\\\((test|all\\\\((.*, *)?test *(,.*)?\\\\))\\\\)\\\\]$\""

src_dirs=()
while IFS= read -r dir; do
	[[ -n "$dir" ]] && src_dirs+=("$dir")
done < <(find crates -mindepth 2 -maxdepth 2 -type d -name src 2>/dev/null | sort)

if [[ "${#src_dirs[@]}" -eq 0 ]]; then
	echo "check-test-layout: OK (no crates/*/src directories)"
	exit 0
fi

# One line per match: <rule-id>|<file>|<line>|<message>.
scan_status=0
scan_output=$(ast-grep scan --inline-rules "$rules" --report-style short "${src_dirs[@]}" 2>/dev/null) ||
	scan_status=$?
if [[ "$scan_status" -gt 1 || ("$scan_status" -eq 1 && -z "$scan_output") ]]; then
	echo "check-test-layout: ast-grep scan failed. Check the installed tool with 'just setup'." >&2
	exit 2
fi

matches=""
while IFS= read -r line; do
	[[ -z "$line" ]] && continue
	if [[ "$line" =~ ^(.+):([0-9]+):[0-9]+:\ error\[([a-z-]+)\]:\ (.*)$ ]]; then
		matches+="${BASH_REMATCH[3]}|${BASH_REMATCH[1]}|${BASH_REMATCH[2]}|${BASH_REMATCH[4]}"$'\n'
	else
		echo "check-test-layout: could not parse ast-grep output: $line" >&2
		exit 2
	fi
done <<<"$scan_output"

# Every `file|line|"path"` of a test-gated module carrying #[path]. Lookups read
# it through here-strings: under pipefail, a reader that stops at its first
# match would kill a piped writer with SIGPIPE (exit 141).
path_links=$(printf '%s' "$matches" | sed -n 's/^test-mod-path|//p')

errors=0
violation() {
	echo "check-test-layout: $1" >&2
	errors=$((errors + 1))
}

# --- Check 1: no test-gated inline module ---
while IFS='|' read -r _ file line name; do
	[[ -z "$file" ]] && continue
	violation "$file:$line: inline test module \`$name\`; move it to a sibling <source>_test.rs."
done < <(printf '%s' "$matches" | grep '^inline-test-mod|' || true)

# --- Check 2: every *_test.rs is linked from its sibling by a test-gated #[path] ---
while IFS= read -r test_file; do
	[[ -z "$test_file" ]] && continue
	dir=$(dirname "$test_file")
	test_base=$(basename "$test_file")
	src_file="$dir/${test_base%_test.rs}.rs"

	if [[ ! -f "$src_file" ]]; then
		violation "$test_file has no sibling source file $src_file"
		continue
	fi
	if ! awk -F'|' -v f="$src_file" -v p="\"$test_base\"" \
		'$1 == f && $3 == p { found = 1 } END { exit !found }' <<<"$path_links"; then
		violation "$src_file is missing
    #[cfg(test)] #[path = \"$test_base\"] mod tests;
  Without it, $test_file is silently skipped by cargo test."
	fi
done < <(find crates -path '*/src/*_test.rs' -type f 2>/dev/null | sort)

# Files listed in sonar.test.inclusions, one per line.
sonar_test_files=""
if [[ -f "$sonar_properties" ]]; then
	sonar_test_files=$(sed -n 's/^sonar\.test\.inclusions=//p' "$sonar_properties" | tr ',' '\n')
fi

# The file a `mod NAME;` declared in <file> loads, by Rust's module-path rules.
#   module_file <declaring-file> <name>
module_file() {
	local dir stem parent
	dir=$(dirname "$1")
	stem=$(basename "$1" .rs)
	case "$stem" in
	lib | main | mod) parent="$dir" ;;
	*) parent="$dir/$stem" ;;
	esac
	if [[ -f "$parent/$2.rs" ]]; then
		echo "$parent/$2.rs"
	elif [[ -f "$parent/$2/mod.rs" ]]; then
		echo "$parent/$2/mod.rs"
	fi
}

# --- Check 3: test-gated `mod NAME;` loads only a test, test-support, or shim file ---
while IFS='|' read -r _ file line name; do
	[[ -z "$file" ]] && continue
	path=$(awk -F'|' -v f="$file" -v l="$line" '$1 == f && $2 == l && !seen { print $3; seen = 1 }' \
		<<<"$path_links")
	if [[ -n "$path" ]]; then
		case "$path" in
		*_test.rs\" | *_test_support.rs\") continue ;;
		esac
		violation "$file:$line: test module \`$name\` loads $path; name it <source>_test.rs."
		continue
	fi
	[[ "$name" == *_test_support ]] && continue

	target=$(module_file "$file" "$name")
	if [[ -z "$target" ]]; then
		violation "$file:$line: cannot resolve the file of test module \`$name\`."
	elif [[ ! -f "${target%.rs}_test.rs" ]]; then
		violation "$file:$line: test module \`$name\` loads $target, which is neither a
  <source>_test.rs nor a *_test_support.rs file and has no sibling ${target%.rs}_test.rs."
	elif ! grep -qxF "$target" <<<"$sonar_test_files"; then
		violation "$file:$line: test-only module $target is not listed in
  sonar.test.inclusions in $sonar_properties."
	fi
done < <(printf '%s' "$matches" | grep '^test-mod|' || true)

while IFS='|' read -r _ file line _; do
	[[ -z "$file" ]] && continue
	case "$file" in
	*_test.rs | *_test_support.rs) continue ;;
	esac
	violation "$file:$line: \`#![cfg(test)]\` makes this file test-only; name it <source>_test.rs."
done < <(printf '%s' "$matches" | grep '^inner-test-gate|' || true)

if [[ "$errors" -gt 0 ]]; then
	echo "check-test-layout: $errors violation(s). See docs/adr/0004-sibling-unit-tests.md." >&2
	exit 1
fi

echo "check-test-layout: OK"
