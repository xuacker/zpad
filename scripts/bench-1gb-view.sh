#!/usr/bin/env bash
# End-to-end large-file view benchmark: release app, mmap virtual tab.
# Usage: scripts/bench-1gb-view.sh [runs]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
bin="$root/target/release/zpad"
file="${ZPAD_1GB_FILE:-/tmp/zpad-1gb.txt}"
runs="${1:-2}"

if [[ ! -x "$bin" ]]; then
  echo "build the release binary first: cargo build --release -p zpad-app" >&2
  exit 1
fi
if [[ ! -f "$file" ]]; then
  echo "missing fixture: $file (set ZPAD_1GB_FILE)" >&2
  exit 1
fi

millis_for() {
  local log="$1" event="$2"
  perl -pe 's/\e\[[0-9;]*[A-Za-z]//g' "$log" \
    | grep "$event" \
    | grep -o 'elapsed_ms=[0-9.]*' \
    | tail -1 \
    | cut -d= -f2 \
    || true
}

for i in $(seq 1 "$runs"); do
  dir="$(mktemp -d)"
  log="$dir/zpad.log"
  start=$(date +%s%N)
  ZPAD_DATA_DIR="$dir" RUST_LOG=zpad=info "$bin" "$file" >"$log" 2>&1 &
  pid=$!
  for _ in $(seq 1 200); do
    if grep -q 'large line index ready' "$log" 2>/dev/null; then break; fi
    sleep 0.05
  done
  frame=$(millis_for "$log" 'first frame')
  index=$(millis_for "$log" 'large line index ready')
  rss=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ' || true)
  hwm=$(awk '/VmHWM:/ {print $2}' "/proc/$pid/status" 2>/dev/null || true)
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  rm -rf "$dir"
  echo "run $i: frame=${frame:-?} ms index=${index:-?} ms rss=${rss:-?} KB peak=${hwm:-?} KB wall=$(( ($(date +%s%N) - start) / 1000000 )) ms"
done
