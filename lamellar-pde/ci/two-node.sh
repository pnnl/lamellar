#!/usr/bin/env bash
# Two-node checks of lamellar-pde on one network backend. Run inside a 2-node allocation, from a pde-dist binary of
# the dist-tests package built with that backend's feature (e.g. --features ucx), at the same path on both nodes:
#
#   ci/two-node.sh <pde-dist binary> <backend: ucx | libfabric | rofi_c> <shared work directory> [threads per PE] [PEs per node]
#
# Runs every subcommand at 2 PEs (1 per node) and at 2 x <PEs per node> PEs (default 16), then the Lanczos case at the
# large PE count under RAYON_NUM_THREADS = 1, 2 and 4: the digests must be equal (tier 1, bitwise at fixed P). Writes
# digests-<backend>-np*.txt in the work directory (visible from both nodes); compare them across backends with
# `diff`. Exit status 0 = all pass.
set -u
BIN=$1 BE=$2 WORK=$3 TPP=${4:-4} PPN=${5:-16}
mkdir -p "$WORK"
fail=0
launch() { # pes pes-per-node args... (NODES, default 2: the launcher needs pes = nodes x pes-per-node)
  local pes=$1 ppn=$2; shift 2
  LAMELLAR_DEADLOCK_WARNING_TIMEOUT=120 timeout -k 15 1500 "$BIN" "$@" -- --nodes "${NODES:-2}" --pes "$pes" --pes-per-node "$ppn" \
    --threads-per-pe "$TPP" --lamellae "$BE"
}
for np in 2 $((2 * PPN)); do
  log="$WORK/all-$BE-np$np.log"
  rm -rf "$WORK/ck-$BE-$np"
  launch "$np" $((np / 2)) all "$WORK/ck-$BE-$np" > "$log" 2>&1
  rc=$?
  grep -E '^(PASS|FAIL) ' "$log"
  grep -E '^(DIGEST|CONFIG) ' "$log" | sort > "$WORK/digests-$BE-np$np.txt"
  if grep -q '^CONFIG .*agreed=false' "$log"; then echo "FAIL all np=$np: the PEs run different kernels"; fail=1; fi
  passes=$(grep -c '^PASS ' "$log")
  if [ $rc -ne 0 ] || [ "$passes" -ne 10 ]; then echo "FAIL all np=$np rc=$rc passes=$passes"; fail=1; fi
  rm -rf "$WORK/ck-$BE-$np"
done
np=$((2 * PPN))
for t in 1 2 4; do
  RAYON_NUM_THREADS=$t launch "$np" "$PPN" tdse > "$WORK/tdse-$BE-np$np-rayon$t.log" 2>&1 || { echo "FAIL tdse rayon=$t"; fail=1; }
  grep '^DIGEST' "$WORK/tdse-$BE-np$np-rayon$t.log" > "$WORK/digest-tdse-$BE-rayon$t.txt"
done
if [ -s "$WORK/digest-tdse-$BE-rayon1.txt" ] && cmp -s "$WORK/digest-tdse-$BE-rayon1.txt" "$WORK/digest-tdse-$BE-rayon2.txt" \
  && cmp -s "$WORK/digest-tdse-$BE-rayon1.txt" "$WORK/digest-tdse-$BE-rayon4.txt"; then
  echo "PASS tdse np=$np: Lanczos digest equal for RAYON_NUM_THREADS = 1, 2, 4 ($(awk '{print $NF}' "$WORK/digest-tdse-$BE-rayon1.txt"))"
else
  echo "FAIL tdse np=$np: digests differ across RAYON_NUM_THREADS"; fail=1
fi
# the redistributing restart: killed after 2 checkpoints at P = 4 (2 per node), resumed at P = 2, 3, 8 (redistributed,
# tier 2) and 4 (bitwise), each also onto another decomposition at that P. P = 3 runs on one node (3 PEs do not split
# evenly over 2 nodes); the checkpoint directory is on the shared work directory.
rs="$WORK/restart-$BE"
rm -rf "$rs"
launch 4 2 restart "$rs" write > "$WORK/restart-$BE-write.log" 2>&1 || { echo "FAIL restart write"; fail=1; }
grep -E '^(PASS|FAIL) ' "$WORK/restart-$BE-write.log"
for p in 2:2:1 3:1:3 8:2:4 4:2:2; do
  np=${p%%:*} nodes=${p#*:} nodes=${nodes%%:*} ppn=${p##*:}
  log="$WORK/restart-$BE-resume-$np.log"
  NODES=$nodes launch "$np" "$ppn" restart "$rs" resume > "$log" 2>&1
  rc=$?
  grep -E '^  restart|^(PASS|FAIL) ' "$log"
  if [ $rc -ne 0 ] || ! grep -q '^PASS restart' "$log"; then echo "FAIL restart resume np=$np rc=$rc"; fail=1; fi
done
grep '^DIGEST' "$WORK/restart-$BE-write.log" >> "$WORK/digests-$BE-np4.txt"
# the wave benchmark (case 4, leapfrog, 96^3) at the large PE count: no solver collective per step, with either halo
# synchronization (the counts at 50 and 100 steps are equal), and the case's accuracy checks
WB="$(dirname "$BIN")/wave_bench"
if [ -x "$WB" ]; then
  BIN="$WB" launch $(( ${NODES:-2} * PPN )) "$PPN" 96 50 > "$WORK/wave-bench-$BE.log" 2>&1
  rc=$?
  grep -E '^(PASS|FAIL) |^BENCH ' "$WORK/wave-bench-$BE.log"
  if [ $rc -ne 0 ] || [ "$(grep -c '^PASS wave_bench' "$WORK/wave-bench-$BE.log")" -ne 2 ]; then echo "FAIL wave_bench rc=$rc"; fail=1; fi
else
  echo "FAIL wave_bench: $WB not built"; fail=1
fi
rm -rf "$rs"
exit $fail
