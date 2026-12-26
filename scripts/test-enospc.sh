#!/usr/bin/env bash
set -euo pipefail

if [[ $(uname -s) != Linux ]]; then
  echo "ENOSPC tests require Linux with tmpfs mount permission" >&2
  exit 3
fi

root=$(mktemp -d /tmp/voom-enospc.XXXXXXXX)
volume=$root/volume
# shellcheck disable=SC2329 # invoked by the EXIT trap below
cleanup() {
  if mountpoint -q "$volume"; then
    # A test process can still be releasing the mount after its last write.
    for _ in {1..10}; do
      if sudo -n umount "$volume"; then break; fi
      sleep 0.1
    done
  fi
  if mountpoint -q "$volume"; then
    echo "ENOSPC volume still mounted at $volume" >&2
    exit 1
  fi
  if [[ -d $volume ]]; then rmdir "$volume"; fi
  if [[ -f $root/results ]]; then unlink "$root/results"; fi
  rmdir "$root"
}
trap cleanup EXIT
echo "ENOSPC fixture $root" >&2
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir "$volume"
touch "$root/results"
sudo -n mount -t tmpfs -o "size=16M,nosuid,nodev,noexec,uid=$UID,mode=0700" tmpfs "$volume"
if [[ $(findmnt -bnro FSTYPE,SIZE -M "$volume") != 'tmpfs 16777216' ]]; then
  echo "Expected a dedicated 16 MiB tmpfs at $volume" >&2
  exit 1
fi

run_case() {
  local name="enospc::$3"
  VOOM_ENOSPC_ROOT="$volume" \
    timeout -k 15s 10m cargo test --locked -p "$1" --test "$2" "$name" -- --ignored --exact |
    tee "$root/results" || return 1
  if ! grep -Fxq "test $name ... ok" "$root/results"; then
    echo "Missing pass for $name in $1/$2" >&2
    return 1
  fi
}

result=0
run_case voom-cli e2e backup || result=1
run_case voom-store store promotion || result=1
exit "$result"
