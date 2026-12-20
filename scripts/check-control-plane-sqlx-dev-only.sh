#!/usr/bin/env bash
set -euo pipefail
meta=$(cat)
echo "$meta" | jq -e '[.packages[] | select(.name == "voom-control-plane")] | length == 1' >/dev/null || {
    echo "check-control-plane-sqlx-dev-only: voom-control-plane not found in cargo metadata" >&2
    exit 1
}
bad=$(echo "$meta" | jq -r \
    '.packages[] | select(.name == "voom-control-plane") | .dependencies[]
     | select((.name | startswith("sqlx")) and .kind != "dev") | "\(.name) \(.kind // "normal")"')
if [ -n "$bad" ]; then
    echo "voom-control-plane has a non-dev sqlx dependency ($bad); keep sqlx under [dev-dependencies]" >&2
    echo "and route SQL through voom-store (ADR 0157)." >&2
    exit 1
fi
