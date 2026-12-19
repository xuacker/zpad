#!/usr/bin/env bash
# Repeatable small-file interaction benchmark: release binary, isolated data
# dir, Xvfb software Vulkan, simulated typing/cursor/edit input.
#
# Usage: scripts/bench-small-file.sh
# Requires: target/release/zpad, Xvfb, xdotool
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
bin="${ZPAD_BIN:-$root/target/release/zpad}"
display="${ZPAD_BENCH_DISPLAY:-:97}"
xvfb_pid=""
app_pid=""
work="$(mktemp -d "${TMPDIR:-/tmp}/zpad-small-perf.XXXXXX")"

cleanup() {
  if [[ -n "$app_pid" ]]; then
    kill "$app_pid" 2>/dev/null || true
    wait "$app_pid" 2>/dev/null || true
  fi
  if [[ -n "$xvfb_pid" ]]; then
    kill "$xvfb_pid" 2>/dev/null || true
    wait "$xvfb_pid" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

[[ -x "$bin" ]] || {
  echo "build the release binary first: cargo build --release -p zpad-app" >&2
  exit 1
}
command -v Xvfb >/dev/null 2>&1 || { echo "Xvfb is required" >&2; exit 1; }
command -v xdotool >/dev/null 2>&1 || { echo "xdotool is required" >&2; exit 1; }

python3 -I - "$work/sample.rs" <<'PY'
import sys
path = sys.argv[1]
lines = [f"fn line_{i}(value: usize) -> usize {{ value + {i} }}" for i in range(80)]
with open(path, "w") as out:
    out.write("\n".join(lines) + "\n")
PY

mkdir -p "$work/data"
Xvfb "$display" -screen 0 1600x1000x24 -nolisten tcp >"$work/xvfb.log" 2>&1 &
xvfb_pid=$!
sleep 1

env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET \
  DISPLAY="$display" \
  VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json \
  ZPAD_PERF=1 \
  ZPAD_DATA_DIR="$work/data" \
  RUST_LOG=zpad=info \
  "$bin" "$work/sample.rs" >"$work/app.log" 2>&1 &
app_pid=$!

wid=""
for _ in $(seq 1 80); do
  wid="$(DISPLAY="$display" xdotool search --onlyvisible --name 'ZPad' 2>/dev/null | head -1 || true)"
  [[ -n "$wid" ]] && break
  sleep 0.1
done
if [[ -z "$wid" ]]; then
  echo "ZPad window did not appear" >&2
  cat "$work/app.log" >&2
  exit 1
fi
sleep 2

DISPLAY="$display" xdotool mousemove --window "$wid" 300 300 click 1
sleep 0.2
DISPLAY="$display" xdotool type --delay 12 \
  'abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz'
sleep 0.3
DISPLAY="$display" xdotool key --repeat 100 --delay 8 Right
sleep 0.3
DISPLAY="$display" xdotool key Return
DISPLAY="$display" xdotool type --delay 15 'second line'
sleep 1.2

kill "$app_pid" 2>/dev/null || true
wait "$app_pid" 2>/dev/null || true
app_pid=""
kill "$xvfb_pid" 2>/dev/null || true
wait "$xvfb_pid" 2>/dev/null || true
xvfb_pid=""

perl -pe 's/\e\[[0-9;]*[A-Za-z]//g' "$work/app.log" \
  | grep -E 'input latency|input state update|perf phase: (open|editor|editor line cache)|opened text document|render frame time' \
  || true
