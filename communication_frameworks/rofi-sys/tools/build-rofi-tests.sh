#!/usr/bin/env bash
# Build a ROFI tree, its tests, the fault-injection shim and its tests, outside autotools, for the dynamic checks
# (fault injection, sanitizers). See rofi/ROFI.md, "Dynamic checks".
#
#   build-rofi-tests.sh <rofi-src-dir> <out-dir>
#
# <rofi-src-dir> is a ROFI tree (communication_frameworks/rofi, or an export of an older commit for before/after runs).
# The fault-injection sources always come from this repository's rofi/tests/fault-inject, so the same tests run
# against every tree. Output:
#   <out>/lib/librofi.a, librofi.so.0 and libpmi_simple.so.0 (the sonames of the autotools build, so librofi.so.0 can
#   stand in for the one a Lamellar binary loads), libfi_inject.so (never built with the sanitizer flags)
#   <out>/bin/rofi_<test> for the tests in <rofi-src-dir>/tests, and bin/fi_tests
#
# Environment:
#   OFI_ROOT        libfabric install prefix with include/ and lib/libfabric.so (required; a shared libfabric is
#                   needed for the LD_PRELOAD shim)
#   CC              compiler (default gcc)
#   SAN_CFLAGS      extra compile flags for ROFI and the tests, e.g. "-fsanitize=address,undefined"
#   SAN_LDFLAGS     extra link flags for the test programs and librofi.so (default: SAN_CFLAGS)
#   PMI             simple (default; srun --mpi=pmi2 or singleton) or pmix (needs PMIX_ROOT with include/ and lib/)
#   PROV            VERBS (default) or CXI;  OFI_VERSION  207 (default);  DEBUG  0 (default) or 1
set -euo pipefail

[ $# = 2 ] || { sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 2; }
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
R=$(cd "$1" && pwd)
mkdir -p "$2"
O=$(cd "$2" && pwd)
FI_DIR="$here/../../rofi/tests/fault-inject"
: "${OFI_ROOT:?set OFI_ROOT to a libfabric install prefix}"
CC=${CC:-gcc}
SAN_CFLAGS=${SAN_CFLAGS:-}
SAN_LDFLAGS=${SAN_LDFLAGS:-$SAN_CFLAGS}
PMI=${PMI:-simple}
PROV=${PROV:-VERBS}
OFI_VERSION=${OFI_VERSION:-207}
DEBUG=${DEBUG:-0}

rm -rf "$O/obj" "$O/lib" "$O/bin"
mkdir -p "$O/obj" "$O/lib" "$O/bin" "$O/inc"
cat > "$O/inc/config.h" <<EOF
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
$([ "$PMI" = pmix ] && printf '#define ROFI_USE_PMIX 1\n#define HAVE_PMIX_H 1\n')
EOF

defs="-D__OFI_PROV_${PROV}__ -D__OFI_VERSION__=$OFI_VERSION"
[ "$DEBUG" = 1 ] && defs="$defs -D_DEBUG"
pmix_inc="" pmix_lib=""
if [ "$PMI" = pmix ]; then
    : "${PMIX_ROOT:?set PMIX_ROOT for PMI=pmix}"
    pmix_inc="-I$PMIX_ROOT/include"
    pmix_lib="-L$PMIX_ROOT/lib -Wl,-rpath,$PMIX_ROOT/lib -lpmix"
fi
# shellcheck disable=SC2086
CF="-std=gnu11 -O1 -g -fno-omit-frame-pointer -fPIC -pthread -Wall $defs -DHAVE_CONFIG_H -I$O/inc -I$OFI_ROOT/include \
    -I$R/src/include -I$R/src/pmi-simple -I$R/src -I$R/uthash/include $pmix_inc"
log="$O/build.log"
: > "$log"
for f in api core mr rt transport; do
    # shellcheck disable=SC2086
    $CC $CF $SAN_CFLAGS -c "$R/src/$f.c" -o "$O/obj/$f.o" 2>>"$log"
done
if [ "$PMI" = pmix ]; then pmi_srcs="simple_pmiutil pmix_pmi"; else pmi_srcs="simple_pmiutil simple_pmi"; fi
for f in $pmi_srcs; do
    # shellcheck disable=SC2086
    $CC $CF $SAN_CFLAGS -w -c "$R/src/pmi-simple/$f.c" -o "$O/obj/$f.o" 2>>"$log"
done
pmi_objs=$(for f in $pmi_srcs; do printf '%s ' "$O/obj/$f.o"; done)
# shellcheck disable=SC2086
$CC -shared -Wl,-soname,libpmi_simple.so.0 -o "$O/lib/libpmi_simple.so.0" $pmi_objs $SAN_LDFLAGS $pmix_lib 2>>"$log"
ln -sf libpmi_simple.so.0 "$O/lib/libpmi_simple.so"
ar rcs "$O/lib/librofi.a" "$O"/obj/{api,core,mr,rt,transport}.o $pmi_objs
# shellcheck disable=SC2086
$CC -shared -Wl,-soname,librofi.so.0 -o "$O/lib/librofi.so.0" "$O"/obj/{api,core,mr,rt,transport}.o \
    -L"$O/lib" -lpmi_simple -L"$OFI_ROOT/lib" -lfabric $SAN_LDFLAGS -lm -pthread 2>>"$log"
ln -sf librofi.so.0 "$O/lib/librofi.so"

# The shim is never sanitized: it runs before the sanitizer runtime would be initialised for it.
$CC -std=gnu11 -O1 -g -fPIC -shared -Wall -I"$OFI_ROOT/include" "$FI_DIR/fi_inject.c" -o "$O/lib/libfi_inject.so" -ldl -pthread 2>>"$log"

# Tests link the static librofi.a and the shared libfabric (so the shim can interpose fi_getinfo/fi_fabric).
LIBS="$O/lib/librofi.a -L$OFI_ROOT/lib -Wl,-rpath,$OFI_ROOT/lib -lfabric $pmix_lib -ldl -lm -pthread"
TI="-I$R/src/include -I$R/tests"
for t in init alloc sub_alloc put get barrier add_u32 multi_mr sharray pp put_bw get_bw randperf index_gather index_gather_buffered; do
    [ -f "$R/tests/$t.c" ] || continue
    case $t in put|put_bw) D="-DROFI_PUT" ;; get|get_bw) D="-DROFI_GET" ;; *) D="" ;; esac
    # shellcheck disable=SC2086
    $CC $CF $SAN_CFLAGS $D $TI "$R/tests/$t.c" "$R/tests/utils.c" -o "$O/bin/rofi_$t" $SAN_LDFLAGS $LIBS 2>>"$log" \
        || echo "link failed: rofi_$t" | tee -a "$log"
done
# shellcheck disable=SC2086
$CC $CF $SAN_CFLAGS -I"$R/src/include" "$FI_DIR/fi_tests.c" -o "$O/bin/fi_tests" $SAN_LDFLAGS $LIBS 2>>"$log"
echo "built $O ($(grep -c 'warning:' "$log" || true) compiler warnings, see build.log)"
