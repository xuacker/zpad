#!/usr/bin/env bash
# P1 large-file engine benchmark: mmap + block line index over a 1 GiB file.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
file="${ZPAD_1GB_FILE:-/tmp/zpad-1gb.txt}"

if [[ ! -f "$file" ]]; then
  echo "generating $file ..." >&2
  python3 -I - "$file" <<'PY'
import sys
path = sys.argv[1]
with open(path, "wb") as out:
    i = 0
    while out.tell() < (1 << 30):
        out.write(
            f"line {i:09d}  the quick brown fox jumps over the lazy dog  {i*37%1000:03d}\n".encode()
        )
        i += 1
PY
fi

ZPAD_1GB_FILE="$file" cargo test -p zpad-text --release --test large_file -- \
  --ignored --nocapture
