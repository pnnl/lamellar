#!/usr/bin/env bash
# Pre-release checks for lamellar-runtime, run locally (a workstation, a VM, or inside a Slurm job). Lamellar does not
# run CI on GitHub; this script runs the steps of .github/workflows/runtime-ci.yml on the machine it is started on.
#
#   ci/local-checks.sh                       every step
#   ci/local-checks.sh --only runtime-tests  one step or group (repeatable, or comma-separated)
#   ci/local-checks.sh --skip doc,deny       everything except these
#   ci/local-checks.sh --list                the steps and their groups
#   ci/local-checks.sh --only solvers        the lamellar-solvers checks (opt-in; or set LAMELLAR_CHECK_SOLVERS=1)
#   ci/local-checks.sh --only openshmem      the lamellar-openshmem checks against this runtime (opt-in; or set
#                                            LAMELLAR_CHECK_OPENSHMEM=1)
#
# Needs: the toolchain pinned in ../rust-toolchain.toml (rustup installs it on first use, with rustfmt and clippy),
# python3 for the clippy ratchet, and the native build tools listed in ../NATIVE_DEPENDENCIES.md. cargo-deny is
# optional: without it the deny steps are skipped with a message; with it they must pass.
# On a shared network file system that does not support file locking (some NFS mounts), `cargo deny check advisories`
# fails to lock its advisory database under $CARGO_HOME: point CARGO_HOME at local disk for that step.
#
# Builds go to $CARGO_TARGET_DIR if set, else ./target. The launched tests start 1-4 PE shmem jobs on this machine
# through the vendored prterun (no network fabric needed); inside a Slurm allocation prterun uses the allocation, so
# run the script directly in the batch script (not under a single-task `srun`).
set -u

# the script's own path, absolute, before the cd below (`--help` reads its header; a relative $0 stops resolving)
SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")" || exit 2
cd "$(dirname "$0")/.." || exit 2   # lamellar-runtime/

# name  group  command (run with bash -e from lamellar-runtime/)
STEPS=(
  "toolchain|toolchain|rustup show active-toolchain && rustc -V | grep -q ' 1\.100\.0 ' || { echo 'expected rustc 1.100.0 (rust-toolchain.toml)'; exit 1; }"
  "fmt|fmt|cargo fmt --all --check && rustfmt --check --edition 2024 --config-path ../rustfmt.toml run_examples.rs run_tests_on_nodes.rs"
  "build|build|cargo build"
  "impl-tests|test|cd impl && cargo test"
  "edition-compat|test|cargo test --profile release-dev --manifest-path tests/edition_compat/Cargo.toml --workspace --lib"
  "runtime-lib|runtime-tests|cargo test --lib"
  "runtime-inproc|runtime-tests|cargo test --test repro --test panic_hook_chain --test typed_handle_checks --test array_reduce --test collective_nonzero_elem --test collective_ticket --test glc_guard_pending --test global_lock_collective_guard --test globalrw_darc_display --test pod_am --test sum_fast"
  "runtime-tokio|runtime-tests|cargo test --features tokio-executor --test tokio_nested_block_on"
  # release-dev: in a debug build one_sided_adapters on shmem-dist-emu outruns its 600 s launcher timeout on 4 cores.
  # Its 4-PE shmem-dist-emu case (8 executor threads) still does on 4 cores, so it is left to the cluster runs.
  # LAMELLAR_BACKEND=shmem is what lamellar_main picks anyway with no network backend compiled in; set, it does not
  # say so on stderr (barrier_turn_wait asserts an empty stderr).
  "runtime-launched|runtime-tests|LAMELLAR_BACKEND=shmem cargo test --profile release-dev --test panic_recovery --test foreign_thread --test one_sided_adapters --test weak_darc_wait_all --test darc_drop_inflight --test darc_am_return --test darc_drop_stall --test darc_upgrade_drop --test barrier_turn_wait --test rdma_local_mr --test gather_uneven -- --skip one_sided_adapters_shmem_dist_emu_4_pes"
  "lint|lint|cd impl && cargo clippy --all-features --tests -- -D warnings"
  "doc|doc|RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --lib"
  "clippy-ratchet|clippy-ratchet|cargo check --lib && { cargo clippy --lib --message-format=json > \"\$RUN_LOCAL_TMP/clippy.json\" || true; } && python3 ci/clippy-ratchet.py \"\$RUN_LOCAL_TMP/clippy.json\" --check ci/clippy-baseline.json"
  # Per backend: the sites that appear only with that backend's feature, each against its own baseline
  # (ci/clippy-baseline-<name>.json). Default features include no network backend, so the step above never sees them.
  "clippy-ucx|clippy-backends|ci/clippy-backend.sh ucx enable-ucx"
  "clippy-ucx-basic|clippy-backends|ci/clippy-backend.sh ucx-basic enable-ucx-basic"
  "clippy-libfabric|clippy-backends|ci/clippy-backend.sh libfabric enable-libfabric"
  "clippy-rofi-c|clippy-backends|ci/clippy-backend.sh rofi-c enable-rofi-c"
  # LINT-PROG1: PMI barriers/exchanges, raw worker flushes and spin loops in the UCX lamellae that do not progress UCX
  # while they wait (allow-list: ci/prog-check.allow). A warning for now: it does not fail the run (NONFATAL below).
  "prog-check|prog-check|python3 ci/prog-check.py"
  "deny|deny|cargo deny --all-features check licenses bans sources"
  "deny-advisories|deny|cargo deny --all-features check advisories"
  # opt-in (not part of "every step"): the separate lamellar-solvers workspace and its own checks
  "solvers|solvers|../lamellar-solvers/ci/local-checks.sh"
  # opt-in: the separate lamellar-openshmem workspace (the OpenSHMEM shim, built against this runtime) and its checks
  "openshmem|openshmem|../lamellar-openshmem/ci/local-checks.sh"
)

usage() { sed -n '2,19p' "$SELF" | sed 's/^# \{0,1\}//'; }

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

echo "lamellar-runtime pre-release checks in $(pwd)"
echo "target dir: ${CARGO_TARGET_DIR:-./target}; $(nproc) CPUs available"

RESULTS=() FAILED=0 WARNED=0
# steps whose failure is reported as a warning and does not fail the run
NONFATAL=" prog-check "
for s in "${STEPS[@]}"; do
  IFS='|' read -r name group cmd <<<"$s"
  if [ ${#ONLY[@]} -gt 0 ] && ! matches "$name" "$group" "${ONLY[@]}"; then continue; fi
  if [ ${#SKIP[@]} -gt 0 ] && matches "$name" "$group" "${SKIP[@]}"; then continue; fi
  if [ "$group" = solvers ] && [ ${#ONLY[@]} -eq 0 ] && [ -z "${LAMELLAR_CHECK_SOLVERS:-}" ]; then
    continue   # opt-in: --only solvers, or LAMELLAR_CHECK_SOLVERS=1
  fi
  if [ "$group" = openshmem ] && [ ${#ONLY[@]} -eq 0 ] && [ -z "${LAMELLAR_CHECK_OPENSHMEM:-}" ]; then
    continue   # opt-in: --only openshmem, or LAMELLAR_CHECK_OPENSHMEM=1
  fi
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
  if [ $rc -eq 0 ]; then status=PASS
  elif [[ "$NONFATAL" == *" $name "* ]]; then status="WARN (exit $rc)"; WARNED=$((WARNED + 1))
  else status="FAIL (exit $rc)"; FAILED=$((FAILED + 1)); fi
  echo "=== $name: $status in ${took}s"
  RESULTS+=("$(printf '%-18s %-16s %6ss' "$name" "$status" "$took")")
done

echo
echo "=== summary"
for r in "${RESULTS[@]+"${RESULTS[@]}"}"; do echo "  $r"; done
[ $WARNED -gt 0 ] && echo "$WARNED non-fatal step(s) warned (see their output above)"
if [ $FAILED -gt 0 ]; then echo "$FAILED step(s) failed"; exit 1; fi
echo "all selected steps passed"
