#!/bin/bash
# Runs every check at the given preemption bounds (default 2 3 4) and prints the RESULT lines.
# Usage: ./run.sh [bound...]      (build first: cargo build --release)
set -u
cd "$(dirname "$0")"
bin="${CARGO_TARGET_DIR:-target}/release/darc-loom"
[ -x "$bin" ] || { echo "build first: cargo build --release" >&2; exit 2; }
bounds="${*:-2 3 4}"
rc=0
for b in $bounds; do
    echo "== preemption bound $b"
    out=$("$bin" all "$b") || rc=1
    grep -E '^RESULT|^  failure|UNEXPECTED|unexpected' <<< "$out"
done
exit $rc
