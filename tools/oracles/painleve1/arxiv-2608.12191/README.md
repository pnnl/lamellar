# Ancillary code

<!-- Origin: ancillary files of arXiv:2608.12191 v2 (https://arxiv.org/abs/2608.12191v2). Modified for this
repository (this header, the citation line, the setup and run commands, and the note on the copies below).
Distributed under the license of this repository (the Battelle BSD-style LICENSE at the repository root), with the
permission of the author. -->

This directory holds the Python scripts for the numerical and symbolic checks in
*K3 atoms of the cubic fourfold and the BPS structure of the Painlevé I determinant line*, arXiv:2608.12191
(<https://arxiv.org/abs/2608.12191v2>). Section numbers below refer to v2 of the paper.

They are copied here as the starting material of the Painlevé I oracles in `..` (see `../README.md`). Every file
starts with a header that names its origin and lists the changes (`MODS`); the computations are unchanged.

## Setup

```
python3 -m venv <venv>
<venv>/bin/pip install -r requirements.txt
```

Run the scripts with `<venv>/bin/python -I -B <script> [options]` from any directory, with `NUMBA_CACHE_DIR` set to a
scratch directory (so that numba's cache is not written next to the scripts). `divisor_check.py` and
`wall_map_multicore.py` find `stokes_cubic.py` beside themselves also under `-I`.

The scripts need numpy, scipy, sympy and numba. They were run with
numpy 2.4.4, scipy 1.17.1, sympy 1.14.0 and numba 0.64.0.

The ODE solves in `stokes_cubic.py` are compiled with numba. The integrator
is DOP853 with scipy's Butcher tableau and scipy's step-size control, so it
takes the same steps as `scipy.integrate.solve_ivp(method='DOP853')`.
Independent solves (grid points, Newton seeds, the five skip Wronskians) run
in parallel threads. `--threads N` sets the number of threads; the default is
all cores (or the `NUMBA_NUM_THREADS` environment variable).

The first run compiles the code, which takes a few seconds; numba caches the
compiled code in `__pycache__/` (or `NUMBA_CACHE_DIR`), and later runs start at once. Runtimes below
are for a 32-core machine with the cache warm.

## Scripts

| Script | What it checks | Paper | Runtime |
|---|---|---|---|
| `gd_reduce.py` | Griffiths–Dwork reduction of the second WKB form to the basis dx/y, x dx/y, giving the coefficients of eq. (9.2). With `--z4`, it gives the reduction of Z₄. | §9.2, §9.4 | seconds |
| `verify_z2.py` | Two symbolic checks: the identity Z₂ = (1/24){log Δ, Z₀} of eq. (9.3), and that the operator annihilates Δ. A contour-integration check of eq. (9.2) at a generic point (a, b), and the b = 0 landmark values Z₀ = β = B(3/4, 3/2) and A = B(1/4, 1/2). | §9.2 | seconds |
| `stokes_cubic.py` | Sibuya solutions of y'' = (x³ + a x) y and the lateral determinant D(a) = W[y₀, y₂]. With `--quick`, it runs only the validation against the Bessel closed form at a = 0, Sibuya's Wronskian W[y₀, y₁] = 2i e^{-iπ/5}, and independence of the cutoff radius (all to about 1e-12). | §9.4 | 2–6 s |
| `wall_map_multicore.py` | Zero walls of D(a, 0): sector zero counts by the argument principle, the indicator h(θ) and its corner jumps, and Newton-polished zeros, compared with the Levin density law. `--threads N` sets the number of threads (`--procs N` is accepted too); `--fast` runs the annulus 10 < \|a\| < 30 on a 480 × 48 grid. | §9.5 | about 2 s |
| `divisor_check.py` | Painlevé I pole data (t*, h) mapped to (a, b) by the pole-limit dictionary, eq. (9.19), and the skip-Wronskian ratios evaluated there (check (ii) of §8.6). The Painlevé I integration uses scipy; the Stokes data use the numba code. | §9.7 | about 2 s |

`wall_map_multicore.py` and `divisor_check.py` import `stokes_cubic.py`, so keep
all three in the same directory.

## Reference output

| File | Run |
|---|---|
| `wall-out.txt` | Wall map on the annulus 14 < \|a\| < 22: 240 angular points, 16 radial points per line, from an earlier single-process version of `wall_map_multicore.py`. |
| `wall-map-14to22-360x23-16proc.out` | Wall map on the annulus 14 < \|a\| < 22: 360 angular points, 23 radial points per line, 16 processes (earlier scipy version; the numba version reproduces it). Its wall report gives ρ·d_c = 1.1978 on the resonance ray, against ρβ = 1.19814. |
