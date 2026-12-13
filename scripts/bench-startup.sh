#!/usr/bin/env bash
# Startup and RSS benchmark for the release binary.
# Usage: scripts/bench-startup.sh [small|medium|large|all]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
bin="$root/target/release/zpad"
mode="${1:-all}"

if [[ ! -x "$bin" ]]; then
  echo "build the release binary first: cargo build --release -p zpad-app" >&2
  exit 1
fi

make_fixture() {
  local path="$1" lines="$2"
  if [[ ! -f "$path" ]]; then
    python3 - "$path" "$lines" <<'PY'
import sys
path, lines = sys.argv[1], int(sys.argv[2])
with open(path, "w") as out:
    for i in range(lines):
        out.write(f"line {i+1:06d}  the quick brown fox jumps over the lazy dog  {i*37%1000:03d}\n")
PY
  fi
}

make_fixture "$root/testdata/large-500k.txt" 500000
make_fixture "$root/testdata/large-20mb.txt" 330000

millis_for() {
  local log="$1" event="$2"
  perl -pe 's/\e\[[0-9;]*[A-Za-z]//g' "$log" \
    | grep "$event" \
    | grep -o 'elapsed_ms=[0-9.]*' \
    | tail -1 \
    | cut -d= -f2 \
    || true
}

run_case() {
  local name="$1" file="$2" runs="${3:-3}"
  echo "== $name =="
  for i in $(seq 1 "$runs"); do
    local dir log pid start open frame rss hwm steady
    dir="$(mktemp -d)"
    log="$dir/zpad.log"
    start=$(date +%s%N)
    ZPAD_DATA_DIR="$dir" RUST_LOG=zpad=info "$bin" "$file" >"$log" 2>&1 &
    pid=$!
    for _ in $(seq 1 160); do
      if grep -q 'first frame' "$log" 2>/dev/null; then break; fi
      sleep 0.05
    done
    open=$(millis_for "$log" 'window opened')
    frame=$(millis_for "$log" 'first frame')
    rss=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ' || true)
    # Let post-frame work settle, then read the kernel's peak RSS.
    sleep 1
    hwm=$(awk '/VmHWM:/ {print $2}' "/proc/$pid/status" 2>/dev/null || true)
    sleep 1
    steady=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ' || true)
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    rm -rf "$dir"
    echo "run $i: open=${open:-?} ms frame=${frame:-?} ms rss=${rss:-?} KB peak=${hwm:-?} KB steady=${steady:-?} KB wall=$(( ($(date +%s%N) - start) / 1000000 )) ms"
  done
}

if [[ "$mode" == "small" || "$mode" == "all" ]]; then
  run_case "small Go file" "$root/testdata/sample.go" 3
fi
if [[ "$mode" == "medium" || "$mode" == "all" ]]; then
  run_case "20 MB / 330k lines" "$root/testdata/large-20mb.txt" 3
fi
if [[ "$mode" == "large" || "$mode" == "all" ]]; then
  run_case "500k lines / 31 MB" "$root/testdata/large-500k.txt" 2
fi

echo
echo "Input latency, 500k-line scroll and 50 MB search:"
echo "  cargo test -p zpad-app --test perf_bench --release -- --ignored --nocapture"
