#!/bin/bash
# Install ONE libshmem with every backend compiled in, plus the two self-contained static families, and build the tests for
# every backend against them:
#
#   tests/stage-all.sh [extra cmake arguments]
#
# The backends are additive cargo features and are chosen at run time with LAMELLAR_BACKEND, so one build serves all of them
# (tests/stage.sh stages one backend at a time; prefer this script). Result: the library, header, pkg-config file, CMake package
# and wrappers in target/stage/all, static families in target/stage/{ucx,libfabric}-static, and the built tests in
# target/tests-build/<backend> for shmem-dist-emu, shmem, ucx-basic, ucx, libfabric-safe-basic and libfabric. Then, inside a
# Slurm allocation:
#
#   ctest --test-dir target/tests-build/<backend> -L single-node --output-on-failure
#   ctest --test-dir target/tests-build/<backend> -L multinode   --output-on-failure   # >= 2 nodes, network backends
#
# Needs cargo-c and CMake >= 3.20; the multi-node tests need prterun (`make prrte`). Compiling is fine on a login node.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
features="ucx-basic ucx libfabric-safe-basic-shared libfabric-shared shmem"
prefix="$root/target/stage/all"
tdir="$root/target/build/all"      # crabtime (a build dependency of lamellar) needs an ancestor directory named `target`
triple="$(rustc -vV | sed -n 's/^host: //p')"
cargo cinstall --help >/dev/null 2>&1 || { echo "tests/stage-all.sh needs cargo-c: cargo install cargo-c" >&2; exit 2; }

echo "== install every backend -> $prefix"
python3 "$root/include/gen_shmem_h.py" "$root/include/shmem.h"
( cd "$root" && cargo cinstall --release --prefix "$prefix" --libdir "$prefix/lib" --target-dir "$tdir" \
    --features "$features" ${SHIM_CARGOFLAGS:-} )
cargo install --path "$root/lamellar-openshmem-tools" --root "$prefix" --force ${SHIM_CARGOFLAGS:-}
"$root/tools/copy-libfabric.sh" "$tdir/$triple" "$prefix/lib"

if [ "${SHMEM_SKIP_STATIC:-0}" != 1 ]; then
  for family in ucx libfabric; do
    echo "== static library for $family -> $root/target/stage/$family-static"
    "$root/tools/build-static.sh" "$family" "$root/target/stage/$family-static"
  done
fi

prrte=""; [ -x "$root/target/fab/prrte/bin/prterun" ] && prrte="$root/target/fab/prrte/bin"
for backend in shmem-dist-emu shmem ucx-basic ucx libfabric-safe-basic libfabric; do
  echo "== build the tests for $backend"
  globals=ON; [ "$backend" = shmem-dist-emu ] && globals=OFF   # the shmem-dist-emu backend cannot register the data segment
  static=ON; static_prefix=""
  case "$backend" in
    ucx*)       family=ucx ;;
    libfabric*) family=libfabric ;;
    *)          family="" ;;
  esac
  # the shmem-dist-emu and shmem backends are part of both static families; the ordinary install's libshmem.a cannot be
  # linked on its own (it was built with libfabric as a shared library), so use the ucx family for them
  [ -n "$family" ] || family=ucx
  [ "${SHMEM_SKIP_STATIC:-0}" = 1 ] && static=OFF || static_prefix="$root/target/stage/$family-static"
  cmake -S "$root/tests" -B "$root/target/tests-build/$backend" -DCMAKE_PREFIX_PATH="$prefix" -DSHMEM_BACKEND="$backend" \
        -DSHMEM_TEST_GLOBALS="$globals" -DSHMEM_TEST_STATIC="$static" ${static_prefix:+-DSHMEM_STATIC_PREFIX="$static_prefix"} \
        ${prrte:+-DSHMEM_PRRTE_DIR="$prrte"} "$@" >/dev/null
  cmake --build "$root/target/tests-build/$backend" -j 8 >/dev/null
done
echo "staged every backend: ctest --test-dir target/tests-build/<backend> -L single-node --output-on-failure"
