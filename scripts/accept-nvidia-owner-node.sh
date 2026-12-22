#!/usr/bin/env bash
set -euo pipefail

# Real-device acceptance for NVENC work dispatched through a storage owner's
# node agent (issue #1167). scripts/accept-nvidia-video-acceleration.sh runs the
# worker and ffmpeg directly, so it cannot show that the control plane assigned
# the device. Each GPU gets its own control plane, owner agent and database, and
# transcodes generated media once with software decode and once with NVIDIA decode.
#
# Not part of `just ci`: it needs an NVIDIA GPU with HEVC NVENC. Evidence is kept.

if (($# == 0)); then
	echo "usage: $0 GPU-<uuid> [GPU-<uuid> ...]" >&2
	exit 2
fi
for device_uuid in "$@"; do
	if [[ ! "$device_uuid" =~ ^GPU-[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$ ]]; then
		echo "invalid full NVIDIA UUID: $device_uuid" >&2
		exit 2
	fi
done
for command_name in cargo ffmpeg ffprobe jq mkvmerge nvidia-smi python3; do
	if ! command -v "$command_name" >/dev/null; then
		echo "required command is missing: $command_name" >&2
		exit 2
	fi
done

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=scripts/acceptance-bootstrap.sh
source "$repo_root/scripts/acceptance-bootstrap.sh"
cargo build \
	-p voom-cli \
	-p voom-api \
	-p voom-node-agent \
	-p voom-scan-worker \
	-p voom-hash-worker \
	-p voom-mkvtoolnix-worker \
	-p voom-ffmpeg-worker \
	-p voom-ffprobe-worker \
	-p voom-verify-artifact-worker
bin_dir="${CARGO_TARGET_DIR:-$repo_root/target}/debug"
evidence=$(mktemp -d /tmp/voom-nvidia-owner-acceptance.XXXXXX)
evidence=$(cd "$evidence" && pwd -P)

voom() {
	"$bin_dir/voom" --database-url "sqlite://$run_dir/voom.db" "$@"
}

# Every transcode the control plane assigned, and every result the worker returned,
# must name this GPU.
check_assignment() {
	python3 - "$run_dir/voom.db" "$1" <<'PY'
import json, sqlite3, sys

database, uuid = sys.argv[1:]
want = {"backend": "nvidia", "device_uuid": uuid, "hardware_token": f"nvidia:{uuid}"}
connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True)
seen = []
for (text,) in connection.execute(
    "SELECT response_json FROM remote_idempotency_keys WHERE response_json IS NOT NULL"
):
    data = json.loads(text).get("data") or {}
    if data.get("operation") == "transcode_video":
        envelope = data["dispatch_payload"]["rendered_payload"]["media_dispatch"]
        seen.append(envelope.get("hardware_assignment"))
reported = [
    json.loads(text)
    for (text,) in connection.execute(
        "SELECT json_extract(result, '$.hardware_assignment') FROM tickets "
        "WHERE kind LIKE '%transcode_video' AND state = 'succeeded'"
    )
    if text is not None
]
for label, assignments in (("assigned", seen), ("reported", reported)):
    if not assignments or any(assignment != want for assignment in assignments):
        sys.exit(f"wrong transcode device {label}: {assignments}")
PY
}

run_transcode() {
	local device_uuid=$1 decode=$2
	run_dir="$evidence/$device_uuid/$decode"
	mkdir -p "$run_dir/library" "$run_dir/staging" "$run_dir/output"
	ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=320x240:rate=30 \
		-t 1 -c:v libx264 -pix_fmt yuv420p "$run_dir/library/source.mkv"
	acceptance_start "$run_dir" --input "$run_dir/library" --staging "$run_dir/staging" \
		--output "$run_dir/output" --bin-dir "$bin_dir" \
		--accelerator-json "$evidence/$device_uuid/bound.txt"

	local input_root policy_version_id input_set_id
	input_root=$(acceptance_root input "$run_dir/library")
	voom profile create --name nvenc --encoder hevc_nvenc --cq 24 --preset p5 \
		--decode "$decode" --output-container mkv >"$run_dir/profile.json"
	printf 'policy "nvenc" {\n  phase transcode {\n    transcode video to hevc using profile "nvenc"\n  }\n}\n' \
		>"$run_dir/policy.voom"
	voom policy create --slug nvenc --file "$run_dir/policy.voom" >"$run_dir/policy.json"
	policy_version_id=$(jq -er '.data.version.version_id' "$run_dir/policy.json")
	voom scan --root "$input_root" >"$run_dir/scan.json"
	voom policy input create-from-scan --root "$input_root" --slug nvenc >"$run_dir/input.json"
	input_set_id=$(jq -er '.data.input_set.input_set_id' "$run_dir/input.json")
	voom compliance execute --policy-version-id "$policy_version_id" \
		--input-set-id "$input_set_id" --staging-root "$run_dir/staging" \
		--output-dir "$run_dir/output" >"$run_dir/execute.json"
	acceptance_stop

	check_assignment "$device_uuid"
	local artifact codec
	artifact=$(find "$run_dir/output" -type f -name '*.mkv')
	codec=$(ffprobe -v error -select_streams v:0 -show_entries stream=codec_name \
		-of csv=p=0 "$artifact")
	if [[ "$codec" != hevc ]]; then
		echo "unexpected output codec: $codec" >&2
		return 1
	fi
	echo "PASS $decode decode: hevc output, assigned and reported device match"
}

# Runs in its own subshell, so the bootstrap's process and descriptors are private.
accept_device() {
	local device_uuid=$1
	trap 'acceptance_stop || :' EXIT
	nvidia-smi -i "$device_uuid" --query-gpu=name,driver_version --format=csv,noheader
	env VOOM_WORKER_ID=1 VOOM_WORKER_EPOCH=0 \
		VOOM_WORKER_SECRET=0123456789abcdef0123456789abcdef \
		VOOM_NVIDIA_DEVICE="$device_uuid" VOOM_NVIDIA_MAX_SESSIONS=1 \
		"$bin_dir/voom-ffmpeg-worker" </dev/null >"$evidence/$device_uuid/bound.txt"
	run_transcode "$device_uuid" software
	run_transcode "$device_uuid" nvidia
}

pids=()
for device_uuid in "$@"; do
	mkdir -p "$evidence/$device_uuid"
	(
		set -e
		accept_device "$device_uuid"
	) >"$evidence/$device_uuid/acceptance.log" 2>&1 &
	pids+=("$!")
done
failed=0
for device_uuid in "$@"; do
	wait "${pids[0]}" || failed=1
	pids=("${pids[@]:1}")
	cat "$evidence/$device_uuid/acceptance.log"
done
echo "evidence kept in: $evidence"
if ((failed != 0)); then
	echo "NVIDIA owner-node acceptance FAILED" >&2
	exit 1
fi
echo "NVIDIA owner-node acceptance passed for $# device(s)"
