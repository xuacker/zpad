#!/usr/bin/env bash
# Runs the 50 MB full-scan search benchmark and prints its timings.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
cargo test -p zpad-app --test perf_bench --release -- \
  --ignored --nocapture search_50mb
