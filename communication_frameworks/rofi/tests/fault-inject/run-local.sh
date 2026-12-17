#!/usr/bin/env bash
# Run the single-process fault-injection tests (fi_tests.c + libfi_inject.so) against one or more builds from
# rofi-sys/tools/build-rofi-tests.sh, and print one line per (test, build).
#
#   run-local.sh <build-dir> [<build-dir> ...]
#
# Needs a node where libfabric's verbs provider opens a device (one PE, singleton PMI). Each run has a timeout, so a
# hang is reported as HANG; a signal as CRASH(<sig>). The expected outcome of every test is in rofi/ROFI.md
# ("Dynamic checks"). Environment:
#   FI_TIMEOUT   seconds per run (default 30)
#   SAN_PRELOAD  libraries to preload before the shim (the gcc ASan/TSan runtime for sanitized builds)
#   FI_LOGDIR    where the per-run logs go (default <build-dir>/fi-logs)
#   FI_ONLY      run only these tests (space-separated)
set -u
TIMEOUT=${FI_TIMEOUT:-30}

# name | ROFI_FI_FAIL rules | defer (1: rules count from after rofi_init, see fi_tests.c) | findings | extra env (optional)
TESTS=(
"init_fail_getinfo|fi_getinfo:1+:-FI_ENODATA|0|R8"
"init_fail_cq_open|fi_cq_open:1:-FI_ENOMEM|0|R8 R16"
"init_fail_av_insert|fi_av_insert:1:-FI_EINVAL|0|R8 R16"
"get_error_then_call|fi_read:1:-FI_EIO,fi_inject_write:*:fake,fi_write:*:fake|1|R1"
"get_eagain_cqerr|fi_read:1+:-FI_EAGAIN,fi_cq_read:1:cqerr,fi_inject_write:*:fake|1|R1 R4"
"put_drop_wait|fi_inject_write:1:drop|1|R3 R9"
"get_drop_sync|fi_read:1:drop|1|R3 R9"
"send_drop|fi_send:1:drop|1|R3"
"cqerr_lost|fi_inject_write:1:cqerr,fi_inject_write:2:-FI_EAGAIN,fi_inject_write:3+:fake|1|R4"
"cq_drain|fi_inject_write:1-3:cqerr,fi_inject_write:4+:fake|1|R12 R9"
"put_out_of_window|fi_inject_write:*:fake,fi_write:*:fake|1|L2"
"bad_pe|fi_inject_write:*:fake,fi_write:*:fake|1|L2"
"coll_join_bad_pe||1|L3"
"eagain_storm|fi_inject_write:1-1000:-FI_EAGAIN,fi_inject_write:*:fake,fi_read:p0.9:-FI_EAGAIN,fi_read:*:fake|1|control"
"atomic_error|fi_atomic:1:-FI_EIO|1|control"
"mt_stress|fi_inject_write:*:fake,fi_write:*:fake,fi_read:*:fake,fi_atomic:*:fake,fi_fetch_atomic:*:fake|1|control"
"mt_stress_real||1|B1 B3 control"
"lost_wait|fi_inject_write:1:lose|1|B2|ROFI_WAIT_TIMEOUT_MS=2000"
"lost_get_sync|fi_read:1:lose|1|B2|ROFI_WAIT_TIMEOUT_MS=2000"
"slow_peer|fi_inject_write:1-8:late=500|1|B2|ROFI_WAIT_TIMEOUT_MS=2000"
"lost_wait_nodeadline|fi_inject_write:1:lose|1|B2 (default: no deadline, HANG expected)|"
)

[ $# -ge 1 ] || { sed -n '2,/^set -u/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 2; }
printf '%-22s %-10s %-26s %s\n' test build outcome detail
for B in "$@"; do
    B=$(cd "$B" && pwd)
    logs=${FI_LOGDIR:-$B/fi-logs}
    mkdir -p "$logs"
    for entry in "${TESTS[@]}"; do
        IFS='|' read -r name rules defer ids xenv <<<"$entry"
        if [ -n "${FI_ONLY:-}" ] && ! [[ " $FI_ONLY " == *" $name "* ]]; then continue; fi
        test=$name
        case $name in init_fail_*) test=init_fail ;; get_eagain_cqerr) test=get_error_then_call ;; bad_pe) test=put_bad_pe ;;
            mt_stress_real) test=mt_stress ;; lost_wait_nodeadline) test=lost_wait ;; esac
        log="$logs/$name.log"
        preload="$B/lib/libfi_inject.so"
        [ -n "${SAN_PRELOAD:-}" ] && preload="$SAN_PRELOAD:$preload"
        # singleton PMI: no launcher variables; the shim is preloaded into the test only, not into timeout(1)
        env -u PMI_FD -u PMI_RANK -u PMI_SIZE -u PMI_PORT timeout -k 5 "$TIMEOUT" \
            env -u ROFI_WAIT_TIMEOUT_MS ROFI_FI_FAIL="$rules" ROFI_FI_DEFER="$defer" ROFI_FI_LOG=1 LD_PRELOAD="$preload" $xenv \
            "$B/bin/fi_tests" "$test" > "$log" 2>&1
        rc=$?
        res=$(grep -a '^RESULT:' "$log" | tail -1 | cut -c9-)
        if [ $rc = 124 ] || [ $rc = 137 ]; then outcome="HANG(${TIMEOUT}s)"
        elif [ $rc -gt 128 ]; then outcome="CRASH(sig $((rc - 128)))"
        else outcome="$(echo "$res" | awk '{for (i = 1; i <= NF; i++) if ($i ~ /^[A-Z][A-Z-]+$/ && $i != "PE") { print $i; exit }}')(rc=$rc)"
        fi
        [ -z "$res" ] && res="$(grep -a -m1 -E 'ERROR|Assertion|AddressSanitizer|runtime error' "$log" | cut -c1-100)"
        printf '%-22s %-10s %-26s %s [%s]\n' "$name" "$(basename "$B")" "$outcome" "${res#* }" "$ids"
    done
done
