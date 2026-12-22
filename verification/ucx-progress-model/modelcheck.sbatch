#!/bin/bash
# One-node batch run of the UCX progress model. Submit from this directory:
#   sbatch -A <account> modelcheck.sbatch                                    # N = 2..4
#   NS="5" sbatch -A <account> --mem=200G --cpus-per-task=32 modelcheck.sbatch   # larger bound
# Build first (cargo build --release) where there is network, so the job needs none.
#SBATCH --job-name=ucx-progress-mc
#SBATCH --nodes=1
#SBATCH --ntasks=1
#SBATCH --cpus-per-task=16
#SBATCH --mem=60G
#SBATCH --time=00:60:00
#SBATCH --output=ucx-progress-mc-%j.out
set -eu
[ -n "${CARGO_HOME:-}" ] && export PATH="$CARGO_HOME/bin:$PATH"
cd "${SLURM_SUBMIT_DIR:-.}"
echo "# job $SLURM_JOB_ID on $(hostname)"
THREADS=${THREADS:-${SLURM_CPUS_PER_TASK:-16}} NS=${NS:-"2 3 4"} TRACES=${TRACES:-traces} ./run.sh "${1:-all}"
