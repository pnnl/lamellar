#!/usr/bin/env bash
# Clippy ratchet for one network backend (run from lamellar-runtime/; used by ci/local-checks.sh):
#   ci/clippy-backend.sh <name> <features> [--write]
# Lints the library with `--features <features>` on top of the defaults, subtracts the sites the default-feature run
# reports (those are held by ci/clippy-baseline.json), and checks the rest against ci/clippy-baseline-<name>.json.
# --write records that baseline instead (first time, or after a burn-down).
set -eu
name=$1 features=$2 mode=${3:---check}
case "$mode" in --check|--write) ;; *) echo "usage: $0 <name> <features> [--write]" >&2; exit 2 ;; esac
tmp=${RUN_LOCAL_TMP:-$(mktemp -d)}
cargo check --lib --features "$features"
cargo clippy --lib --features "$features" --message-format=json > "$tmp/clippy-$name.json" || true
cargo clippy --lib --message-format=json > "$tmp/clippy-default.json" || true
python3 ci/clippy-ratchet.py "$tmp/clippy-$name.json" --minus "$tmp/clippy-default.json" "$mode" "ci/clippy-baseline-$name.json"
