#!/bin/bash
# Larger checks of the Darc model. Run from this directory on a machine with enough memory (the N=3 checks hold
# tens of millions of state fingerprints). Prints one RESULT line per check plus each property's status; writes the
# counterexample traces to $TRACES (default ./traces).
#
#   ./run.sh            # the pass set (every fix on) at N=2 and N=3, then the must-fail set at N=2 and N=3
#   ./run.sh pass       # only the pass set
#   ./run.sh mustfail   # only the must-fail set
#   THREADS=16 ./run.sh
set -u
cd "$(dirname "$0")"
THREADS=${THREADS:-$(nproc)}
TRACES=${TRACES:-traces}
mkdir -p "$TRACES"
cargo build --release --offline -q 2>/dev/null || cargo build --release -q || exit 2
BIN=${CARGO_TARGET_DIR:-target}/release/darc-model
echo "# $(date -Is) $(rustc --version) stateright $(grep -A1 'name = "stateright"' Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p') threads=$THREADS"
echo "# cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //') x $(nproc), mem $(free -g | awk '/Mem/{print $2}')G"
PASS="drop drop-sends2 drop-weak-upg2 conv-lock conv-weak conv-weak-small conv-lock-drop conv-full c4fix-late-puts mf-c4-visible"
MUSTFAIL="mf-h1 mf-grwd-drop1 mf-c1 mf-c1-order mf-c4 drop-weak hardening"
case "${1:-all}" in
  pass) SETS="$PASS" ;;
  mustfail) SETS="$MUSTFAIL" ;;
  *) SETS="$PASS $MUSTFAIL" ;;
esac
for n in 2 3; do
  for c in $SETS; do
    /usr/bin/time -f "  maxrss_kb=%M wall=%e" "$BIN" "$c" "$n" "$THREADS" "$TRACES"
  done
done
