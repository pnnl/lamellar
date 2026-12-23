#!/usr/bin/env bash
# Two-node checks of lamellar-openshmem on one network backend, against the in-tree lamellar-runtime. Run inside an
# allocation of 2 nodes, after staging the backend (tests/stage.sh <backend> or tests/stage-all.sh), with the staged tree
# at the same path on both nodes:
#
#   ci/two-node.sh <backend: ucx | libfabric | ...> [PEs per node, default 16] [threads per PE, default 4]
#
# 1. The backend's whole CTest suite (single-node, multinode and aslr labels, at the sizes in tests/CMakeLists.txt).
# 2. The test programs again at 2 nodes x <PEs per node> PEs with LAMELLAR_THREADS=<threads per PE>, checked the same way
#    (tests/cmake/expect.cmake: exit status 0, the marker once per PE, no failure text).
# Exit status 0 = all pass.
set -u
BE=${1:?usage: ci/two-node.sh <backend> [PEs per node] [threads per PE]} PPN=${2:-16} TPP=${3:-4}
cd "$(dirname "$0")/.." || exit 2   # lamellar-openshmem/
build="target/tests-build/$BE"
[ -f "$build/CTestTestfile.cmake" ] || { echo "ci/two-node.sh: $build is not staged (tests/stage.sh $BE)" >&2; exit 2; }
run=$(sed -n 's/^LamellarShmem_DIR:PATH=//p' "$build/CMakeCache.txt")/../../../bin/oshrun
[ -x "$run" ] || { echo "ci/two-node.sh: no oshrun next to the staged library ($run)" >&2; exit 2; }
# the vendored prterun from `make prrte`, as tests/stage.sh configures for the CTest suite
[ -x target/fab/prrte/bin/prterun ] && export PATH="$PWD/target/fab/prrte/bin:$PATH"
fail=0

echo "=== ctest $BE (all labels)"
ctest --test-dir "$build" --output-on-failure || fail=1

np=$((2 * PPN))
echo "=== $BE at 2 nodes x $PPN PEs, LAMELLAR_THREADS=$TPP"
# name  program  markers expected  pattern  extra environment
CASES=(
  "ring|ring|$np|-> OK|"
  "full|full|$np|all checks passed|"
  "globals|globals|$np|all checks passed|SHMEM_WARN_DATA=1"
  "bulk|bulk|$np|all checks passed|"
  "nbi|nbi|$np|nbi OK|"
  "atomicity|atomicity|1|atomicity OK|SHMEM_TEST_N=20000"
  "hello_cxx|hello|$np|\\(C\\+\\+\\): OK|"
  "reduce_check|reduce_check|1|reduce_check np=$np finished|"
  "va_collectives|va_collectives|$np|va_collectives OK|SHMEM_SYMMETRIC_VA=1"
)
for c in "${CASES[@]}"; do
  IFS='|' read -r name prog expect pattern extra <<<"$c"
  start=$(date +%s)
  env SHMEM_SYMMETRIC_SIZE=67108864 LAMELLAR_HEAP_SIZE=1073741824 LAMELLAR_THREADS="$TPP" LAMELLAR_BACKEND="$BE" $extra \
    cmake "-DRUN=$run" "-DLAUNCH=-N 2 --pes-per-node $PPN" "-DPROG=$build/$prog" "-DEXPECT=$expect" "-DPATTERN=$pattern" \
    -DTIMEOUT=600 -P tests/cmake/expect.cmake > "$build/scale-$name.log" 2>&1
  rc=$?
  if [ $rc -eq 0 ]; then echo "PASS $name 2x$PPN ($(( $(date +%s) - start ))s)"
  else echo "FAIL $name 2x$PPN (exit $rc, $(( $(date +%s) - start ))s)"; tail -30 "$build/scale-$name.log"; fail=1; fi
done
[ $fail -eq 0 ] && echo "all two-node checks passed ($BE)" || echo "two-node checks FAILED ($BE)"
exit $fail
