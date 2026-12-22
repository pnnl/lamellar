#!/bin/bash
# Regenerate the Painleve I oracle references and run the paper's float64 tracking through the checker, on one node.
# Submit from the repository root (site options such as partition and node exclusions go on the command line):
#   P1_PY=<python of the reference venv> sbatch --no-requeue --exclusive -N1 -t 60 \
#       -o tools/oracles/painleve1/logs/job-%j.out tools/oracles/painleve1/job.sh [anc poles tritronquee f64]
# anc: the imported scripts' own quick checks (arxiv-2608.12191/); poles, tritronquee: the mpmath references;
# f64: impl_paper_f64.py and check.py on its results.
set -uo pipefail
PY=${P1_PY:-python3}
S=tools/oracles/painleve1
A=$S/arxiv-2608.12191
PARTS=${*:-anc poles tritronquee f64}
export OMP_NUM_THREADS=8 OPENBLAS_NUM_THREADS=8 MKL_NUM_THREADS=8 NUMBA_NUM_THREADS=${NUMBA_NUM_THREADS:-16}
export NUMBA_CACHE_DIR=$(mktemp -d)
trap 'rm -rf "$NUMBA_CACHE_DIR"' EXIT
fail=0
t() { local name=$1; shift; /usr/bin/time -f "$name: wall %e s, peak RSS %M kB" "$@" || { echo "FAILED: $name"; fail=1; }; }
echo "parts: $PARTS; cpus $(nproc); start $(date -u +%FT%TZ)"
for p in $PARTS; do
  case $p in
    anc)
      t stokes_cubic-quick "$PY" -I -B $A/stokes_cubic.py --quick
      t verify_z2 "$PY" -I -B $A/verify_z2.py
      t gd_reduce "$PY" -I -B $A/gd_reduce.py
      t divisor_check "$PY" -I -B $A/divisor_check.py
      t wall_map-fast "$PY" -I -B $A/wall_map_multicore.py --fast ;;
    poles) t gen_poles "$PY" -I -B $S/gen_poles.py ;;
    tritronquee) t gen_tritronquee "$PY" -I -B $S/gen_tritronquee.py ;;
    f64)
      t impl_paper_f64 "$PY" -I -B $S/impl_paper_f64.py --outdir $S
      for r in $S/results-*f64*.json; do
        echo "== check $r"; "$PY" -I -B $S/check.py "$r" --ref $S/reference/poles.json --all; rc=$?
        # the paper's setting (rtol 1e-12) must pass; the looser tolerances are reported only
        if [ "$r" = $S/results-paper-f64.json ] && [ $rc -ne 0 ]; then fail=1; fi
      done ;;
  esac
done
echo "end $(date -u +%FT%TZ) fail=$fail"
exit $fail
