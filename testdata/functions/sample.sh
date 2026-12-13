#!/usr/bin/env bash
set -euo pipefail

greet() {
    local name="$1"
    printf 'Hello, %s\n' "$name"
}

function add() {
    local a="$1"
    local b="$2"
    printf '%s\n' "$((a + b))"
}

main() {
    greet "ZPad"
    add 2 3
}

main "$@"
