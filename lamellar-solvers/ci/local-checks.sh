#!/usr/bin/env bash
# Pre-release checks for lamellar-solvers, run locally (a workstation, a VM, or inside a Slurm job), with the same
# command line as lamellar-runtime/ci/local-checks.sh:
#
#   ci/local-checks.sh                       every step
#   ci/local-checks.sh --only test           one step or group (repeatable, or comma-separated)
#   ci/local-checks.sh --skip launched,deny  everything except these
#   ci/local-checks.sh --list                the steps and their groups
#
# Needs: the toolchain pinned in ../rust-toolchain.toml, and for the `lamellar` steps the native build tools listed in
# ../NATIVE_DEPENDENCIES.md (the dist-tests package builds the runtime with its default shmem backend and the vendored
# prterun launcher). cargo-deny is optional: without it the deny step is skipped with a message.
# The 2-node checks on network backends are not here: see ci/two-node.sh.
#
# Builds go to $CARGO_TARGET_DIR if set, else ./target. The launched step starts 1-4 PE shmem jobs on this machine.
set -u

SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
cd "$(dirname "$0")/.." || exit 2   # lamellar-solvers/

# name  group  command (run with bash -e from lamellar-solvers/)
STEPS=(
  "toolchain|toolchain|rustup show active-toolchain && rustc -V | grep -q ' 1\.100\.0 ' || { echo 'expected rustc 1.100.0 (rust-toolchain.toml)'; exit 1; }"
  "fmt|fmt|cargo fmt --all --check"
  "build|build|cargo build --all-targets && cargo build --no-default-features --all-targets"
  "test|test|cargo test --profile release-dev"
  "test-no-rayon|test|cargo test --profile release-dev --no-default-features"
  "examples|test|cargo run --profile release-dev --example xx_chain && cargo run --profile release-dev --example heat2d"
  "lint|lint|cargo clippy --all-targets -- -D warnings && cargo clippy --no-default-features --all-targets -- -D warnings && cargo clippy --features lamellar --all-targets -- -D warnings"
  "lint-dist|lint|cargo clippy --profile release-dev -p lamellar-solvers-dist-tests --all-targets -- -D warnings"
  "doc|doc|RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --features lamellar"
  "launched|launched|cargo test --profile release-dev -p lamellar-solvers-dist-tests"
  "runtime-lock|isolation|git diff --quiet HEAD -- ../lamellar-runtime/Cargo.lock ../lamellar-runtime/Cargo.toml || { echo 'the runtime manifest or lock file changed'; exit 1; }"
  "deny|deny|cargo deny --all-features check licenses bans sources"
)

usage() { sed -n '2,14p' "$SELF" | sed 's/^# \{0,1\}//'; }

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

echo "lamellar-solvers pre-release checks in $(pwd)"
echo "target dir: ${CARGO_TARGET_DIR:-./target}; $(nproc) CPUs available"

RESULTS=() FAILED=0
for s in "${STEPS[@]}"; do
  IFS='|' read -r name group cmd <<<"$s"
  if [ ${#ONLY[@]} -gt 0 ] && ! matches "$name" "$group" "${ONLY[@]}"; then continue; fi
  if [ ${#SKIP[@]} -gt 0 ] && matches "$name" "$group" "${SKIP[@]}"; then continue; fi
  if [ "$group" = deny ] && ! cargo deny --version >/dev/null 2>&1; then
    echo "=== $name: SKIPPED (cargo-deny is not installed; cargo install cargo-deny to run it)"
    RESULTS+=("$(printf '%-18s SKIPPED (no cargo-deny)' "$name")")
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
