#!/usr/bin/env bash
set -euo pipefail

root=${VOOM_CHECK_CONSTRAINT_ROOT:-.}
helper='crates/voom-store/src/test_support.rs'
matches=()
# macOS grep reports a missing folder as "no match".
if [[ ! -d "$root/crates" ]]; then
    echo "check-check-constraint-bypass: $root/crates is not a folder" >&2
    exit 2
fi
find_matches() {
    # Not rg: it skips files matched by ignore rules, so the check could miss them.
    grep -RIil --include='*.rs' 'ignore_check_constraints' "$root/crates" || [[ $? -eq 1 ]]
}
# Assigned first, so that a search error stops the check instead of passing it.
found=$(find_matches)
while IFS= read -r path; do
    [[ -z "$path" ]] || matches+=("$path")
done <<< "$found"

errors=0
if (( ${#matches[@]} > 0 )); then
    for path in "${matches[@]}"; do
        relative=${path#"$root/"}
        if [[ "$relative" != "$helper" ]]; then
            echo "check-check-constraint-bypass: $relative uses raw ignore_check_constraints" >&2
            echo "  Route the operation through voom_store::test_support::with_check_constraints_disabled." >&2
            errors=$((errors + 1))
        fi
    done
fi

if (( errors > 0 )); then
    echo "check-check-constraint-bypass: $errors violation(s)." >&2
    exit 1
fi

echo "check-check-constraint-bypass: OK"
