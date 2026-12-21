#!/usr/bin/env bash
# Two-node checks of lamellar-solvers on one network backend. Run inside a 2-node allocation, from a binary of the
# dist-tests package built with that backend's feature (e.g. --features ucx), at the same path on both nodes:
#
#   ci/two-node.sh <solvers-dist binary> <backend: ucx | libfabric | rofi_c> <shared work directory> [threads per PE]
#
# The work directory must be visible from both nodes (the checkpoint tests check that). Writes digests-<backend>-*.txt
# there; compare them across backends with `diff` (tier 1: equal bits at a fixed PE count). Exit status 0 = all pass.
set -u
BIN=$1 BE=$2 WORK=$3 TPP=${4:-4}
mkdir -p "$WORK"
fail=0
launch() { # pes pes-per-node args...
  local pes=$1 ppn=$2; shift 2
  LAMELLAR_DEADLOCK_WARNING_TIMEOUT=120 timeout -k 15 900 "$BIN" "$@" -- --nodes 2 --pes "$pes" --pes-per-node "$ppn" \
    --threads-per-pe "$TPP" --lamellae "$BE"
}
for np in 2 4; do
  log="$WORK/all-$BE-np$np.log"
  rm -rf "$WORK/ck-$BE-$np"
  launch "$np" $((np / 2)) all "$WORK/ck-$BE-$np" > "$log" 2>&1
  rc=$?
  grep -E '^(PASS|FAIL) ' "$log"
  grep '^DIGEST' "$log" | sort > "$WORK/digests-$BE-np$np.txt"
  passes=$(grep -c '^PASS ' "$log")
  if [ $rc -ne 0 ] || [ "$passes" -ne 13 ]; then echo "FAIL all np=$np rc=$rc passes=$passes"; fail=1; fi
done
# kill and resume across processes: an uninterrupted run, a run that exits right after checkpoint 3, a resumed run
ck="$WORK/ck-$BE-kill"
rm -rf "$ck" "$ck-full"
launch 2 1 ckpt "$ck-full" full > "$WORK/kill-$BE-full.log" 2>&1
launch 2 1 ckpt "$ck" die:3 > "$WORK/kill-$BE-die.log" 2>&1
die_rc=$?
launch 2 1 ckpt "$ck" resume > "$WORK/kill-$BE-resume.log" 2>&1
a=$(grep '^DIGEST' "$WORK/kill-$BE-full.log" | awk '{print $NF}')
b=$(grep '^DIGEST' "$WORK/kill-$BE-resume.log" | awk '{print $NF}')
if [ -n "$a" ] && [ "$a" = "$b" ] && [ $die_rc -ne 0 ]; then
  echo "PASS kill/resume np=2: final state bitwise equal ($a), killed run exited $die_rc"
else
  echo "FAIL kill/resume np=2: full=$a resumed=$b killed-rc=$die_rc"; fail=1
fi
echo "DIGEST np=2 ckpt-final-killed $b" >> "$WORK/digests-$BE-np2.txt"
exit $fail
