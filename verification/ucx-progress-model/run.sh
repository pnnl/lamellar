#!/bin/bash
# Checks of the UCX progress model. Run from this directory (or through modelcheck.sbatch). Prints one RESULT line per
# check plus each property's status; writes the counterexample traces to $TRACES (default ./traces).
#
#   ./run.sh                 # every configuration at N = 2, 3, 4 (NS to change)
#   ./run.sh pass            # only the ones that must pass
#   ./run.sh mustfail        # only the ones that must give a counterexample
#   NS="2 3 4 5" THREADS=16 ./run.sh
set -u
cd "$(dirname "$0")"
THREADS=${THREADS:-$(nproc)}
TRACES=${TRACES:-traces}
NS=${NS:-"2 3 4"}
mkdir -p "$TRACES"
cargo build --release --offline -q 2>/dev/null || cargo build --release -q || exit 2
BIN=${CARGO_TARGET_DIR:-target}/release/ucx-progress-model
echo "# $(date -Is) $(rustc --version) stateright $(grep -A1 'name = "stateright"' Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p') threads=$THREADS"
echo "# cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //') x $(nproc), mem $(free -g | awk '/Mem/{print $2}')G"
echo "# model commit: $(git log -1 --format=%h 2>/dev/null) (runtime code followed: runtime/ucx-hard-0.9 with the TEARDOWN2 fix / f2107df0 / ff92137c^)"
PASS="fixed fixed2 fixed2-nobg fixed-rc base-teardown2-rc base-f1-rc"
MUSTFAIL="base-f1 base-teardown2 fixed-nobg"
case "${1:-all}" in
  pass) SETS="$PASS" ;;
  mustfail) SETS="$MUSTFAIL" ;;
  *) SETS="$PASS $MUSTFAIL" ;;
esac
for n in $NS; do
  for c in $SETS; do
    /usr/bin/time -f "  maxrss_kb=%M wall=%e" "$BIN" "$c" "$n" "$THREADS" "$TRACES"
  done
done
