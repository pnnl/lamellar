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
# the number of subcommands that `all` runs, read from its list in the harness source (one PASS line each)
ALL_N=$(sed -n '/Some("all") => (/,/\.map(String::from)/p' "$(dirname "$0")/../dist-tests/src/main.rs" |
  grep -cE '^ *"[a-z0-9-]+",$')
[ "$ALL_N" -gt 0 ] || { echo "FAIL: cannot read the list of \`all\` from dist-tests/src/main.rs"; exit 1; }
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
  grep -E '^(DIGEST|CONFIG) ' "$log" | sort > "$WORK/digests-$BE-np$np.txt"
  if grep -q '^CONFIG .*agreed=false' "$log"; then echo "FAIL all np=$np: the PEs run different kernels"; fail=1; fi
  passes=$(grep -c '^PASS ' "$log")
  if [ $rc -ne 0 ] || [ "$passes" -ne "$ALL_N" ]; then echo "FAIL all np=$np rc=$rc passes=$passes of $ALL_N"; fail=1; fi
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
# modp block Wiedemann (divide-and-conquer BM) killed by SIGKILL on both nodes after at least 10 logged terms, then
# resumed from seq.bin and the checkpoint: the resumed run must report `resumed true` and the uninterrupted rank
mk="$WORK/mk-$BE"
rm -rf "$mk" "$mk-full"
launch 2 1 modp-kill "$mk-full" full > "$WORK/modp-kill-$BE-full.log" 2>&1
launch 2 1 modp-kill "$mk" run > "$WORK/modp-kill-$BE-run.log" 2>&1 &
lp=$!
slog="$mk/modp-kill/seq.bin"
for _ in $(seq 1 600); do # 40-byte header, 44-byte records at b = 2
  sz=$(stat -c %s "$slog" 2> /dev/null || echo 0)
  [ "$sz" -ge $((40 + 44 * 10)) ] && break
  kill -0 $lp 2> /dev/null || break
  sleep 0.1
done
# the bracket keeps the pattern from matching this srun's own command line
srun --overlap -N2 --ntasks-per-node=1 pkill -KILL -f "modp-kil[l] $mk run" > /dev/null 2>&1
wait $lp
run_rc=$?
launch 2 1 modp-kill "$mk" resume > "$WORK/modp-kill-$BE-resume.log" 2>&1
res_rc=$?
a=$(grep -o 'modp-kill full: rank [0-9]*' "$WORK/modp-kill-$BE-full.log" | awk '{print $NF}')
b=$(grep -o 'modp-kill resume: rank [0-9]* resumed true' "$WORK/modp-kill-$BE-resume.log" | awk '{print $4}')
if [ -n "$a" ] && [ "$a" = "$b" ] && [ $run_rc -ne 0 ] && [ $res_rc -eq 0 ]; then
  echo "PASS modp kill/resume np=2: SIGKILL at $sz bytes of seq.bin, resumed rank $b, killed run exited $run_rc"
else
  echo "FAIL modp kill/resume np=2: full=$a resumed=$b killed-rc=$run_rc resume-rc=$res_rc"; fail=1
fi
exit $fail
