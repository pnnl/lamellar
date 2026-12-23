#!/usr/bin/env bash
# Pre-release checks for lamellar-openshmem against the in-tree lamellar-runtime, run locally (a workstation, a VM, or
# inside a Slurm job), with the same command line as lamellar-runtime/ci/local-checks.sh:
#
#   ci/local-checks.sh                       every step
#   ci/local-checks.sh --only ctest-shmem    one step or group (repeatable, or comma-separated)
#   ci/local-checks.sh --skip ctest          everything except these
#   ci/local-checks.sh --list                the steps and their groups
#
# Needs: the toolchain pinned in ../rust-toolchain.toml, python3, CMake >= 3.20, and the native build tools listed in
# ../NATIVE_DEPENDENCIES.md (the ucx/libfabric/rofi check builds the vendored UCX, libfabric and PMIx). cargo-c
# (`cargo install cargo-c`) is optional: without it the ctest steps are skipped with a message; with it they must pass.
# The 2-node checks on the network backends are not here: see ci/two-node.sh.
#
# Builds go to $CARGO_TARGET_DIR if set, else ./target; tests/stage.sh always stages under ./target. The ctest step
# starts 2-4 PE jobs of the single-node shmem backend on this machine.
set -u

SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
cd "$(dirname "$0")/.." || exit 2   # lamellar-openshmem/

# The crates that must come from this checkout (the runtime and the crates lamellar-runtime/Cargo.toml patches).
INTREE='^(lamellar|lamellar-impl|lamellar-prof|rofisys|pmi|lamellar-libfabric|lamellar-libfabric-sys|lamellar-libfabric-src|lamellar-ucx-sys) v'

# name  group  command (run with bash -e from lamellar-openshmem/)
STEPS=(
  "toolchain|toolchain|rustup show active-toolchain && rustc -V | grep -q ' 1\.100\.0 ' || { echo 'expected rustc 1.100.0 (rust-toolchain.toml)'; exit 1; }"
  "fmt|fmt|cargo fmt --all --check && cargo fmt --all --check --manifest-path lamellar-openshmem-tools/Cargo.toml"
  # every Lamellar crate in the graph (all transport features) resolves to this checkout, none to crates.io
  "runtime-path|isolation|cargo tree --features ucx,libfabric,rofi -e normal,build --prefix none > \"\$RUN_LOCAL_TMP/tree.txt\" && grep -q '^lamellar v.* (.*/lamellar-runtime)\$' \"\$RUN_LOCAL_TMP/tree.txt\" && ! grep -E '$INTREE' \"\$RUN_LOCAL_TMP/tree.txt\" | grep -v ' (/'"
  "build|build|cargo build --release && cargo check --release --features ucx,libfabric,rofi"
  "tools-test|test|cargo test --manifest-path lamellar-openshmem-tools/Cargo.toml"
  "header|test|bash tests/check_header.sh \"\${CARGO_TARGET_DIR:-target}/release/libshmem.so\""
  "ctest-shmem|ctest|tests/stage.sh shmem && ctest --test-dir target/tests-build/shmem -L single-node --output-on-failure"
  # (skipped outside a git checkout, e.g. a `git archive` copy)
  "runtime-lock|isolation|! git rev-parse --is-inside-work-tree >/dev/null 2>&1 && echo 'not a git checkout: skipped' || git diff --quiet HEAD -- ../lamellar-runtime/Cargo.lock ../lamellar-runtime/Cargo.toml || { echo 'the runtime manifest or lock file changed'; exit 1; }"
)

usage() { sed -n '2,16p' "$SELF" | sed 's/^# \{0,1\}//'; }

ONLY=() SKIP=()
while [ $# -gt 0 ]; do
  case "$1" in
    --only) ONLY+=(${2//,/ }); shift 2 ;;
    --only=*) v=${1#--only=}; ONLY+=(${v//,/ }); shift ;;
    --skip) SKIP+=(${2//,/ }); shift 2 ;;
    --skip=*) v=${1#--skip=}; SKIP+=(${v//,/ }); shift ;;
    --list) for s in "${STEPS[@]}"; do IFS='|' read -r n g _ <<<"$s"; printf '%-18s %s\n' "$n" "$g"; done; exit 0 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

known() { for s in "${STEPS[@]}"; do IFS='|' read -r n g _ <<<"$s"; [ "$1" = "$n" ] || [ "$1" = "$g" ] && return 0; done; return 1; }
for w in "${ONLY[@]+"${ONLY[@]}"}" "${SKIP[@]+"${SKIP[@]}"}"; do
  known "$w" || { echo "unknown step or group: $w (see --list)" >&2; exit 2; }
done
matches() { local n=$1 g=$2; shift 2; for w in "$@"; do [ "$w" = "$n" ] || [ "$w" = "$g" ] && return 0; done; return 1; }

RUN_LOCAL_TMP=$(mktemp -d) || exit 2
export RUN_LOCAL_TMP
trap 'rm -rf "$RUN_LOCAL_TMP"' EXIT
export CARGO_TERM_COLOR=${CARGO_TERM_COLOR:-always}

echo "lamellar-openshmem pre-release checks in $(pwd)"
echo "target dir: ${CARGO_TARGET_DIR:-./target}; $(nproc) CPUs available"

RESULTS=() FAILED=0
for s in "${STEPS[@]}"; do
  IFS='|' read -r name group cmd <<<"$s"
  if [ ${#ONLY[@]} -gt 0 ] && ! matches "$name" "$group" "${ONLY[@]}"; then continue; fi
  if [ ${#SKIP[@]} -gt 0 ] && matches "$name" "$group" "${SKIP[@]}"; then continue; fi
  if [ "$group" = ctest ] && ! cargo cinstall --help >/dev/null 2>&1; then
    echo "=== $name: SKIPPED (cargo-c is not installed; cargo install cargo-c to run it)"
    RESULTS+=("$(printf '%-18s SKIPPED (no cargo-c)' "$name")")
    continue
  fi
  echo "=== $name: $cmd"
  start=$(date +%s)
  bash -e -c "$cmd"
  rc=$?
  took=$(( $(date +%s) - start ))
  if [ $rc -eq 0 ]; then status=PASS; else status="FAIL (exit $rc)"; FAILED=$((FAILED + 1)); fi
  echo "=== $name: $status in ${took}s"
  RESULTS+=("$(printf '%-18s %-16s %6ss' "$name" "$status" "$took")")
done

echo
echo "=== summary"
for r in "${RESULTS[@]+"${RESULTS[@]}"}"; do echo "  $r"; done
if [ $FAILED -gt 0 ]; then echo "$FAILED step(s) failed"; exit 1; fi
echo "all selected steps passed"
