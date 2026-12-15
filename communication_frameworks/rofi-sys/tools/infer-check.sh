#!/usr/bin/env bash
# Run Infer (Pulse, RacerD, starvation) over ROFI's library sources in the 8 build configurations
# (verbs/cxi x __OFI_VERSION__ 207/119 x _DEBUG off/on). See rofi/ROFI.md, "Further static analysis (Goblint, Infer)".
#
#   infer-check.sh <rofi-dir> <out-dir>
#
# For each configuration, <out-dir>/<config>/ holds Infer's results directory (infer-out/, with report.txt and
# report.json) and capture.log; <out-dir>/summary.txt counts the issues by configuration and type.
#
# Environment:
#   INFER        the infer command (default: infer; tested with v1.3.0). Every path below must be visible to it, which
#                matters when it runs in a container.
#   OFI_INC      libfabric include dir (default: the vendored libfabric-src headers in this repository)
#   CXI_INC      dir holding fi_cxi_ext.h (default: the vendored libfabric-src CXI provider headers)
#   CONFIGS      configurations to run (default: all 8), e.g. "verbs-207-nodebug cxi-119-debug"
#   WITH_DRIVER  1: also capture the Goblint driver and the libfabric/PMI models from rofi/tests/goblint, so RacerD and
#                starvation see ROFI's entry points called from threads (default 0). __VERIFIER_nondet_int has no
#                body, which Infer treats as an unknown function returning any value.
set -euo pipefail

[ $# = 2 ] || { sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 2; }
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
R=$(cd "$1" && pwd)
mkdir -p "$2"
O=$(cd "$2" && pwd)
LFSRC="$here/../../libfabric-src/libfabric"
OFI_INC=${OFI_INC:-$LFSRC/include}
CXI_INC=${CXI_INC:-$LFSRC/prov/cxi/include}
GOB="$here/../../rofi/tests/goblint"
WITH_DRIVER=${WITH_DRIVER:-0}
read -r -a infer <<< "${INFER:-infer}"
CONFIGS=${CONFIGS:-"verbs-207-nodebug verbs-207-debug verbs-119-nodebug verbs-119-debug cxi-207-nodebug cxi-207-debug cxi-119-nodebug cxi-119-debug"}

mkdir -p "$O/inc/rdma"
# ROFI includes <rdma/fi_cxi_ext.h>; the provider tree keeps it outside rdma/
[ -f "$CXI_INC/fi_cxi_ext.h" ] && cp "$CXI_INC/fi_cxi_ext.h" "$O/inc/rdma/"
cat > "$O/inc/config.h" <<'CFG'
#define HAVE_STDIO_H 1
#define HAVE_STDLIB_H 1
#define HAVE_STRING_H 1
#define HAVE_UNISTD_H 1
#define HAVE_INTTYPES_H 1
#define HAVE_STDINT_H 1
#define HAVE_SYS_SOCKET_H 1
#define HAVE_RDMA_FABRIC_H 1
#define PACKAGE "rofi"
#define VERSION "0.1"
#define PACKAGE_NAME "Rust OFI Library"
#define PACKAGE_VERSION "0.1"
CFG

srcs=("$R/src/api.c" "$R/src/core.c" "$R/src/mr.c" "$R/src/rt.c" "$R/src/transport.c")
if [ "$WITH_DRIVER" = 1 ]; then
    srcs+=("$GOB/driver.c" "$GOB/fake_fabric.c" "$GOB/fake_pmi.c")
fi

: > "$O/summary.txt"
for cfg in $CONFIGS; do
    IFS=- read -r prov ver dbg <<< "$cfg"
    defs=(-DHAVE_CONFIG_H "-D__OFI_PROV_${prov^^}__" "-D__OFI_VERSION__=$ver")
    [ "$dbg" = debug ] && defs+=(-D_DEBUG)
    d="$O/$cfg"
    rm -rf "$d"
    mkdir -p "$d"
    for f in "${srcs[@]}"; do
        "${infer[@]}" capture -o "$d/infer-out" --continue -- clang -std=gnu11 -c "${defs[@]}" \
            -I"$O/inc" -I"$OFI_INC" -I"$CXI_INC" -I"$R/src/include" -I"$R/src/pmi-simple" -I"$R/uthash/include" \
            -I"$R/src" -Wno-deprecated-declarations "$f" -o /dev/null >> "$d/capture.log" 2>&1 \
            || echo "capture failed: $f" >> "$d/capture.log"
    done
    "${infer[@]}" analyze -o "$d/infer-out" --pulse --racerd --starvation --no-progress-bar > "$d/analyze.log" 2>&1 \
        || echo "analyze failed" >> "$d/analyze.log"
    {
        echo "== $cfg ($(grep -c 'capture failed' "$d/capture.log" || true) capture failures)"
        if [ -f "$d/infer-out/report.txt" ]; then
            sed -nE 's/^[^ ]+:[0-9]+: (error|warning): (.*)$/\2/p' "$d/infer-out/report.txt" | sort | uniq -c
        else
            echo "  no report"
        fi
    } >> "$O/summary.txt"
done
cat "$O/summary.txt"
