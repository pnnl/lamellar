#!/usr/bin/env bash
# Build ROFI's library sources under clang's thread-safety analysis in all 8 configurations
# (verbs/cxi x __OFI_VERSION__ 207/119 x _DEBUG off/on) and fail on any diagnostic.
#
# The lock annotations live in rofi/src/include/rofi_internal.h (ROFI_REQUIRES, ROFI_EXCLUDES, ...) and expand to
# nothing on gcc. See rofi/ROFI.md, "Dynamic checks".
#
#   thread-safety-check.sh             check communication_frameworks/rofi (the source of truth)
#   thread-safety-check.sh <rofi-dir>  check another ROFI tree (for example a scratch copy)
#
# Environment:
#   CLANG      clang to use (default: clang on PATH). clang >= 13 works; 13 and 16 were tested.
#   OFI_INC    libfabric include dir (default: the vendored libfabric-src headers in this repository)
#   CXI_INC    dir holding fi_cxi_ext.h (default: the vendored libfabric-src CXI provider headers)
#   TSA_FLAGS  extra flags (default: none). The FI_MR_BASIC deprecation message (a #pragma in fabric.h) is silenced.
# Exit status: 0 when every configuration is clean, 1 on any diagnostic or compile error.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROFI=$(cd "${1:-$here/../../rofi}" && pwd)
LFSRC="$here/../../libfabric-src/libfabric"
CLANG=${CLANG:-clang}
OFI_INC=${OFI_INC:-$LFSRC/include}
CXI_INC=${CXI_INC:-$LFSRC/prov/cxi/include}
command -v "$CLANG" >/dev/null || { echo "clang not found (set CLANG)" >&2; exit 1; }
[ -f "$OFI_INC/rdma/fabric.h" ] || { echo "libfabric headers not found in $OFI_INC (set OFI_INC)" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# The configure-time defines the sources read; no PMIx (the PMI layer has no locks).
cat > "$tmp/config.h" <<'EOF'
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
EOF
mkdir -p "$tmp/rdma"
[ -f "$CXI_INC/fi_cxi_ext.h" ] && cp "$CXI_INC/fi_cxi_ext.h" "$tmp/rdma/"

flags=(-std=gnu11 -fsyntax-only -Wthread-safety -Wthread-safety-beta -Wno-deprecated-declarations -Wno-#pragma-messages
       -DHAVE_CONFIG_H -I"$tmp" -I"$OFI_INC" -I"$ROFI/src/include" -I"$ROFI/src/pmi-simple" -I"$ROFI/uthash/include")
# shellcheck disable=SC2206
extra=(${TSA_FLAGS:-})

echo "$("$CLANG" --version | head -1)"
status=0
for prov in VERBS CXI; do
    if [ $prov = CXI ] && [ ! -f "$tmp/rdma/fi_cxi_ext.h" ]; then
        echo "SKIP cxi: fi_cxi_ext.h not found in $CXI_INC (set CXI_INC)"; status=1; continue
    fi
    for ver in 207 119; do
        for dbg in 0 1; do
            defs=(-D__OFI_PROV_${prov}__ -D__OFI_VERSION__=$ver)
            [ $dbg = 1 ] && defs+=(-D_DEBUG)
            tag="${prov,,}-v$ver-dbg$dbg"
            n=0
            for f in api core mr rt transport; do
                out=$("$CLANG" "${flags[@]}" "${extra[@]}" "${defs[@]}" "$ROFI/src/$f.c" 2>&1) || true
                if [ -n "$out" ]; then
                    echo "$out" | sed "s|^|[$tag] |"
                    n=$((n + $(echo "$out" | grep -c -E 'warning:|error:' || true)))
                fi
            done
            printf '%-16s %s\n' "$tag" "$([ $n = 0 ] && echo clean || echo "$n diagnostic(s)")"
            [ $n = 0 ] || status=1
        done
    done
done
exit $status
