#!/usr/bin/env bash
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
while IFS= read -r name; do
    unset "$name"
done < <(git rev-parse --local-env-vars)
mkdir "$scratch/bin" "$scratch/repo"
git -C "$scratch/repo" init -q
printf 'staged content\n' > "$scratch/repo/staged"
export GIT_INDEX_FILE="$scratch/index"
git -C "$scratch/repo" add staged
before=$(git -C "$scratch/repo" write-tree)

# Emulate the downstream advisory checkout overwriting any inherited index.
cat > "$scratch/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == 'audit --deny warnings' ]] || exit 90
if [[ -n "${GIT_INDEX_FILE+x}" ]]; then
    printf 'advisory index\n' > "$GIT_INDEX_FILE"
fi
exit "${AUDIT_TEST_STATUS:-0}"
CARGO
chmod +x "$scratch/bin/cargo"

PATH="$scratch/bin:$PATH" just --justfile "$repo/justfile" audit
cmp "$scratch/repo/staged" <(git -C "$scratch/repo" show :staged)
[[ $(git -C "$scratch/repo" write-tree) == "$before" ]]
if PATH="$scratch/bin:$PATH" AUDIT_TEST_STATUS=42 just --justfile "$repo/justfile" audit; then
    echo 'FAIL: audit failure was swallowed' >&2
    exit 1
else
    status=$?
    [[ $status == 42 ]] || { echo "FAIL: expected audit exit 42, got $status" >&2; exit 1; }
fi
[[ $(git -C "$scratch/repo" write-tree) == "$before" ]]
echo 'audit-index-selftest: staged tree preserved and failures propagated'
