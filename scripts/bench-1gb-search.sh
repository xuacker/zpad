#!/usr/bin/env bash
# P2 search benchmark over the 1 GiB mmap snapshot.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
file="${ZPAD_1GB_FILE:-/tmp/zpad-1gb.txt}"

if [[ ! -f "$file" ]]; then
  echo "missing $file; run scripts/bench-1gb.sh first" >&2
  exit 1
fi

ZPAD_1GB_FILE="$file" cargo test -p zpad-search --release --test large_file_search -- \
  --ignored --nocapture
