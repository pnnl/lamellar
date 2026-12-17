#!/usr/bin/env bash
# Multi-PE dynamic checks, run inside a Slurm allocation (PEs spread over its nodes): the fault-injection and real-failure tests
# of fi_tests.c (mp_*), the mt_stress workload, and ROFI's own test programs, against one or more builds from
# rofi-sys/tools/build-rofi-tests.sh. See rofi/ROFI.md, "Dynamic checks", for what each test proves.
#
#   run-multi.sh <set> <out-dir> <build-dir> [<build-dir> ...]
#     <set>  fault   the mp_* tests (2 PEs)
#            suite   ROFI's tests/ programs (FI_NPES PEs)
#            mt      mt_stress across FI_NPES PEs (the TSan workload)
#            all     all three
#
# Environment:
#   FI_NPES      PEs for suite/mt (default: the allocation's node count)
#   FI_TIMEOUT   seconds per launch (default 120); a launch that runs out is reported as HANG
#   FI_LAUNCH    launcher prefix (default: srun --mpi=pmi2; ROFI's simple PMI speaks the PMI-1 wire protocol, which
#                Slurm's pmi2 plugin serves). Appended: -n <npes> -N <nodes>, nodes = min(npes, allocation's nodes), so
#                4 PEs on 2 nodes run 2 per node.
#   SAN_PRELOAD  libraries to preload ahead of the shim (gcc ASan/TSan runtime for sanitized builds)
# ROFI picks its provider itself (verbs on InfiniBand); FI_PROVIDER is deliberately not set.
set -u
[ $# -ge 3 ] || { sed -n '2,/^set -u/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 2; }
SET=$1
OUT=$2
shift 2
mkdir -p "$OUT"
NPES=${FI_NPES:-${SLURM_JOB_NUM_NODES:-2}}
TIMEOUT=${FI_TIMEOUT:-120}
LAUNCH=${FI_LAUNCH:-srun --mpi=pmi2 --kill-on-bad-exit=0 --wait=0}
NODES=${SLURM_JOB_NUM_NODES:-$NPES}

# name | npes | ROFI_FI_FAIL | ROFI_FI_RANKS | defer | fi_tests test | findings | extra env (optional; set for that launch only)
# mp_killed_peer: without a wait deadline (the default) HANG is the expected outcome when a get is in flight to the dead
# peer (ROFI-B2); ERROR-RETURNED is the R3/R4/R12 path. The *_deadline entries set ROFI_WAIT_TIMEOUT_MS=5000: every
# survivor must return -110 (or, in the barrier, abort) within about 5 s. See rofi/ROFI.md, "Dynamic checks".
FAULT=(
"mp_init_fail|2|fi_getinfo:1+:-FI_ENODATA||0|init_fail|R8 R10"
"mp_barrier_cqerr|2|fi_cq_read:2:cqerr|1|1|mp_barrier_cqerr|R2"
"mp_killed_peer|2|||0|mp_killed_peer|R3 R4 R12 B2"
"mp_killed_peer_deadline|2|||0|mp_killed_peer|B2|ROFI_WAIT_TIMEOUT_MS=5000"
"mp_killed_peer_deadline4|4|||0|mp_killed_peer|B2|ROFI_WAIT_TIMEOUT_MS=5000"
"mp_killed_peer_barrier|4|||0|mp_killed_peer_barrier|B2|ROFI_WAIT_TIMEOUT_MS=5000"
"mp_provider_nonexistent|2|||0|init_fail|R8 R16|FI_PROVIDER=nonexistent"
"mp_provider_nonexistent4|4|||0|init_fail|R8 R16|FI_PROVIDER=nonexistent"
"mp_sub_alloc_overlap|4|||0|mp_sub_alloc_overlap|R7"
"mp_out_of_window|2|||0|mp_out_of_window|L2"
"mp_sub_alloc_bad|2|||0|mp_sub_alloc_bad|L3"
)
SUITE="put get barrier add_u32 sub_alloc multi_mr pp sharray put_bw get_bw randperf index_gather index_gather_buffered"

run() { # build name npes rules ranks defer cmd...
    local B=$1 name=$2 npes=$3 rules=$4 ranks=$5 defer=$6
    shift 6
    local log="$OUT/$(basename "$B").$name.log"
    local preload="$B/lib/libfi_inject.so"
    [ -n "${SAN_PRELOAD:-}" ] && preload="$SAN_PRELOAD:$preload"
    local t0=$SECONDS nn=$npes
    [ "$nn" -gt "$NODES" ] && nn=$NODES
    # srun forwards the environment; the shim is preloaded into the PEs only
    local xenv=${XENV_RUN:-}
    env -u ROFI_WAIT_TIMEOUT_MS ROFI_FI_FAIL="$rules" ROFI_FI_RANKS="$ranks" ROFI_FI_DEFER="$defer" ROFI_FI_LOG=1 $xenv \
        timeout -k 15 "$TIMEOUT" $LAUNCH -n "$npes" -N "$nn" \
        env LD_PRELOAD="$preload" "$@" > "$log" 2>&1
    local rc=$?
    local outcome
    # 124/137 is a HANG only when the launch ran into the timeout: srun also exits 137 when a PE was SIGKILLed, which is
    # how the mp_killed_peer* tests kill their victim; a prompt exit after that is the expected outcome, not a hang
    if { [ $rc = 124 ] || [ $rc = 137 ]; } && [ $((SECONDS - t0)) -ge "$TIMEOUT" ]; then outcome="HANG(${TIMEOUT}s)"
    elif grep -aq -E 'ERROR: (AddressSanitizer|LeakSanitizer)|WARNING: ThreadSanitizer|runtime error:' "$log"; then
        outcome="SANITIZER(rc=$rc)"
    else outcome="rc=$rc"
    fi
    local res
    res=$(grep -a '^RESULT:' "$log" | cut -c9- | tr '\n' ';' | cut -c1-160)
    [ -z "$res" ] && res=$(grep -a -m1 -E 'SUCCESS|FAIL' "$log" | sed 's/\x1b\[[0-9;]*m//g' | cut -c1-60)
    printf '%-26s %-10s %-4s %-18s %4ss %s\n' "$name" "$(basename "$B")" "$npes" "$outcome" $((SECONDS - t0)) "$res" | tee -a "$OUT/summary.txt"
}

printf '%-26s %-10s %-4s %-18s %5s %s\n' test build npes outcome time result | tee -a "$OUT/summary.txt"
for B in "$@"; do
    B=$(cd "$B" && pwd)
    if [ "$SET" = fault ] || [ "$SET" = all ]; then
        for entry in "${FAULT[@]}"; do
            IFS='|' read -r name npes rules ranks defer test ids xenv <<<"$entry"
            XENV_RUN=$xenv run "$B" "$name" "$npes" "$rules" "$ranks" "$defer" "$B/bin/fi_tests" "$test"
        done
    fi
    if [ "$SET" = mt ] || [ "$SET" = all ]; then
        run "$B" mt_stress "$NPES" "" "" 0 "$B/bin/fi_tests" mt_stress
    fi
    if [ "$SET" = suite ] || [ "$SET" = all ]; then
        for t in $SUITE; do
            [ -x "$B/bin/rofi_$t" ] || continue
            if [ "$t" = randperf ]; then
                for op in put get; do run "$B" "rofi_randperf_$op" "$NPES" "" "" 0 "$B/bin/rofi_$t" -o $op; done
            else
                run "$B" "rofi_$t" "$NPES" "" "" 0 "$B/bin/rofi_$t"
            fi
        done
    fi
done
