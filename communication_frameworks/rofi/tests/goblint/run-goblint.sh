#!/usr/bin/env bash
# Run Goblint's race, deadlock and may-lock analyses over ROFI with the driver main() and the libfabric/PMI models in
# this directory. See rofi/ROFI.md, "Further static analysis (Goblint, Infer)".
#
#   run-goblint.sh <rofi-dir> <out-dir>
#
# <rofi-dir> is a ROFI tree (communication_frameworks/rofi, or an export of an older commit); the driver and models
# always come from this directory. Writes <out-dir>/goblint.log (all messages) and <out-dir>/summary.txt (the race,
# deadlock and lock-related warnings, sorted and de-duplicated).
#
# Environment:
#   GOBLINT      the goblint command (default: goblint; tested with v2.9.0). Every path below must be visible to it,
#                which matters when it runs in a container.
#   OFI_INC      libfabric include dir (default: the vendored libfabric-src headers in this repository)
#   PROV         VERBS (default) or CXI;  OFI_VERSION  207 (default);  DEBUG  0 (default) or 1
#   GOBLINT_ARGS extra arguments
set -euo pipefail

[ $# = 2 ] || { sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 2; }
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
R=$(cd "$1" && pwd)
mkdir -p "$2"
O=$(cd "$2" && pwd)
LFSRC="$here/../../../libfabric-src/libfabric"
OFI_INC=${OFI_INC:-$LFSRC/include}
PROV=${PROV:-VERBS}
OFI_VERSION=${OFI_VERSION:-207}
DEBUG=${DEBUG:-0}
read -r -a gob <<< "${GOBLINT:-goblint}"
read -r -a extra <<< "${GOBLINT_ARGS:-}"

mkdir -p "$O/inc"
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

defs=(-D "__OFI_PROV_${PROV}__" -D "__OFI_VERSION__=$OFI_VERSION" -D HAVE_CONFIG_H)
[ "$DEBUG" = 1 ] && defs+=(-D _DEBUG)
cppflags=()
for d in "${defs[@]}"; do [ "$d" = -D ] || cppflags+=(--set 'pre.cppflags[+]' "-D$d"); done

# Goblint keeps its preprocessed files in ./.goblint, so run in the output dir (parallel runs then do not collide).
cd "$O"
"${gob[@]}" \
    -I "$O/inc" -I "$OFI_INC" -I "$LFSRC/prov/cxi/include" -I "$R/src/include" -I "$R/src/pmi-simple" -I "$R/src" \
    -I "$R/uthash/include" "${cppflags[@]}" \
    --set 'ana.activated[+]' deadlock --set 'ana.activated[+]' maylocks --set 'ana.activated[+]' threadJoins \
    --enable ana.sv-comp.functions \
    "${extra[@]}" \
    "$here/driver.c" "$here/fake_fabric.c" "$here/fake_pmi.c" \
    "$R/src/api.c" "$R/src/core.c" "$R/src/mr.c" "$R/src/rt.c" "$R/src/transport.c" \
    > "$O/goblint.log" 2>&1 || true

# Strip colour codes; keep the analysis warnings that matter for locking.
sed 's/\x1b\[[0-9;]*m//g' "$O/goblint.log" > "$O/goblint.txt"
grep -E '^\[(Warning|Error)\]\[(Race|Deadlock|Unknown|Imprecise|Assert)\]|^\[Error\]|Fatal|exception' "$O/goblint.txt" \
    | sort | uniq > "$O/summary.txt" || true
grep -cE '^\[Warning\]\[Race\]' "$O/goblint.txt" | sed 's/^/race warnings: /' >> "$O/summary.txt" || true
grep -cE '^\[Warning\]\[Deadlock\]' "$O/goblint.txt" | sed 's/^/deadlock warnings: /' >> "$O/summary.txt" || true
grep -E 'vars = |live: |dead: |race: |total memory locations' "$O/goblint.txt" >> "$O/summary.txt" || true
echo "goblint output in $O/goblint.log; summary in $O/summary.txt"
