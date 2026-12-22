# Painlevé I oracles

Reference solutions of Painlevé I, `q'' = 6 q^2 + t`, for the nonlinear solver stack (`lamellar-solvers`
Newton–Krylov, continuation and time integrators, through `lamellar-pde`). The Rust cases are
`lamellar_pde::cases::painleve1`, `lamellar-pde/tests/painleve1_serial.rs` and the `painleve1` subcommand of
`lamellar-pde/dist-tests`. The layout follows the other oracles: `reference/*.json` holds the mpmath references with
their tolerance model, an implementation writes a results file, and `check.py RESULTS.json --all` checks it.

| file | what it is |
|---|---|
| `arxiv-2608.12191/` | the ancillary scripts of arXiv:2608.12191 v2, imported with the author's permission under the repository LICENSE (see "Origin and license") |
| `p1lib.py` | mpmath helpers: Taylor stepper, Laurent series at a pole and the pole fit, the Hamiltonian series, the tritronquée asymptotic series |
| `gen_poles.py` | case (a), the seeded pole-to-pole trajectory: writes `reference/poles.json` |
| `gen_tritronquee.py` | case (b), the tritronquée: writes `reference/tritronquee.json` |
| `impl_paper_f64.py` | the paper's float64 tracking (`divisor_check.py`), in the results format: `results-*-f64*.json` |
| `check.py` | the checker (standard library only) |
| `gen_rust_reference.py` | writes `lamellar-pde/src/cases/painleve1/reference.rs` from the references (standard library only) |
| `job.sh` | regenerates everything on one node (parts `anc poles tritronquee f64`); about two minutes in total |
| `requirements.txt` | the pinned Python packages |

## Running

Make a virtual environment from PyPI with `requirements.txt` (Python 3.10 or later). Run every script with
`python -I -B`, from the repository root, and set `NUMBA_CACHE_DIR` to a scratch directory (job.sh does). The mpmath
work belongs on a compute node, not a login node:

    P1_PY=<venv>/bin/python sbatch --no-requeue --exclusive -N1 -t 30 tools/oracles/painleve1/job.sh
    python3 -I tools/oracles/painleve1/gen_rust_reference.py       # after a regeneration
    python3 -I tools/oracles/painleve1/check.py RESULTS.json --all  # any implementation

A results file is `{"implementation": {...}, "results": {case_id: {"eps": e, field: value, ...}}}`. Here `eps` is
the implementation's stated relative accuracy: its own error estimate, for example the Richardson estimate of its
integrator. Every tolerance is `tol_per_eps * max(eps, 1e3 u)`, with `u = 2^-53`. A case's own `eps` overrides
`implementation.eps`, and `--eps` overrides both. Complex values are `{"re": .., "im": ..}`. A list field may give a
subset as `{"index": [...], "value": [...]}`. `check.py` prints PASS, FAIL, or INFO. INFO marks a value that is
reported only, or whose tolerance is vacuous at the stated eps. The exit status is 1 on any FAIL.

## Case (a): the seeded pole trajectory

The seed is the pole datum `(t*, h) = (a_seed / 2^(-1/5), 0)`, with `a_seed = -6.206794377` (the n = 1 zero of the
paper's lateral determinant, sec. 9.4). The trajectory runs three poles each way along the real axis, as
`divisor_check.py` does (sec. 9.7).

At a pole, `q = sum c_k D^k` with `D = t - t*`, `c_-2 = 1`, `c_2 = -t*/10`, `c_3 = -1/6`, and `c_4 = h` free. The
recursion is `(k(k-1) - 12) c_k = 6 sum' c_i c_j + [k=2] t* + [k=3]`. The paper's dictionary is
`a = 2^(1/5) t*` and `b = -28 2^(-4/5) h`.

Each leg:

1. Restarts at `t* + dir d0` (`d0 = 1/4`) from the order-160 series.
2. Taylor-integrates in mpmath (step a fixed fraction of the radius of convergence).
3. Fits the next `(t*, h)` by Newton twice: order 160 at `|q| >= 30`, and order 14 at `|q| >= 1e5`. The two fits
   agree to about `1e-31` in `h`.

The H invariant is checked twice. First, the `D^0` coefficient of the Laurent series of
`H = q'^2/2 - 2 q^3 - t q` is exactly `-14 h`, by series algebra. Second, the finite part of `H` computed from the
integrated state at `|q| ~ 100` (not the fit point) equals `-14 h` to about `1e-74`. References are computed at 60
and 80 digits and agree to more than 30 digits. `ref_error` is the larger of that agreement and the fit-order
agreement, at most `1.5e-30`.

| pole | t* | h |
|---|---|---|
| -3 | -12.2617235833484246561445703543 | 0.402159300867571185040522853875 |
| -2 | -10.6473556952687679665117043524 | 0.259466158073779848422302736657 |
| -1 | -8.94939100793081971710789426368 | 0.124566299155195072420866751849 |
| +1 | -5.09337123863511541752716181456 | -0.108369131120331986861059924381 |
| +2 | 2.71826664814528859573140480088 | -0.0490244844952277850653372378489 |
| +3 | 5.93655813641196760306965235984 | -0.222555862291950552084183699601 |

### Tolerances (case a)

An implementation is assumed to make relative errors of at most `eps` in the state `(q, q')`, at each leg's start
and at each leg's matching point. The error of pole `j` then propagates through the chain:

    A_j = sum_k |P_{j<-k}| (G_k + |K_k|)      (row sums)

The terms are:

- `P_{j<-k} = J_j ... J_{k+1}` is the product of the leg Jacobians `d(t*, h)_next / d(t*, h)_prev`.
- `G_k` is the sensitivity of the leg-k fit to relative errors in `(q, q')` at the matching point. It takes the
  larger of `|q| = 30` and `|q| = 300`, which covers implementations that match anywhere in that range, such as the
  paper's script at `|q| = 300`.
- `K_k` is the sensitivity of the leg-k datum to relative errors in the state at the leg's start.

The tolerance is `10 A_j max(eps, 1e3 u)`. A tolerance above `0.1 max(1, |value|)` would not test anything, so
check.py reports such a value as INFO (`vacuous_above`). The invariant is checked as a difference of terms of size
`H_scale = q'^2/2 + 2|q|^3 + |t q|` at the implementation's own check point, to `10 max(eps, 1e3 u) H_scale`. The
implementation reports `H_scale`.

The conditioning is strongly uneven:

- `A_ts` is about `1.4e3` (pole -1), `1.4e7` (pole -2), `4.7e7` (pole -3), `3.2e3` (pole +1), `2.9e13` (pole +2)
  and `2.4e13` (pole +3).
- `A_h` is `5e7` or more for every pole. That is because the fit of `h` at `|q| = 300` is ill-conditioned (`G_h` is
  about `3e7`). At `|q| = 30`, `G_h` is about `5e4`.
- The leg from +1 to +2 has Jacobian about `[[2.2e4, -3.6e5], [-9.2e2, 1.6e4]]`. This is an intrinsic exponential
  dichotomy, not a defect of any method. A float64 computation of poles +2 and +3 therefore cannot do better than
  about `1e-3` in `t*`.

### The paper's float64 results

`impl_paper_f64.py` runs `divisor_check.py` as published, with DOP853 at `rtol = 1e-12`, an order-14 restart and
fit, and the blow-up event at `|q| = 300`. Its stated eps is `max(rtol, restart truncation) = 2.0e-12`. With that
eps it passes every enforced check. Its errors against the references:

| pole | t* error | h error |
|---|---|---|
| -1 | 2.8e-10 | ~1e-6 |
| -2 | 4.7e-7 | ~2e-6 |
| -3 | 9.8e-7 | ~3e-6 |
| +1 | 7.0e-10 | ~1e-6 |
| +2 | 0.205 | 1.3e-2 |
| +3 | 0.173 | 1.6e-2 |

For poles +2 and +3 the checks are INFO (vacuous at this eps).

The paper's table (v2, sec. 9.7) agrees with the references to its printed digits for poles -3 to +1. For +2 and +3
it prints 2.90683 and 6.09494. The script, run here, gives 2.92347 and 6.10909. The references are 2.71827 and
5.93656.

The size of these errors follows from the conditioning above: `A_ts(+2) u` is about `3e-3`, and the order-14
restart truncation at `d0 = 1/4` is `2e-12` relative. An order-30 restart (variant `order30`) improves `t*` of
poles -1 and +1 to about `3e-11` and `6e-11`, but not `h`. Each float64 datum is still the pole datum of a nearby
solution, so the divisor statement of the paper is not affected by these digits. The looser rtols (`1e-10`, `1e-8`)
also pass at their own eps.

## Case (b): the tritronquée

The tritronquée here is the real solution with `y ~ -sqrt(-t/6)` as `t -> -inf`, pole-free in the sector
`|arg(-t)| < 4π/5`. Its asymptotic series is `y ~ -sqrt(x/6) sum_m b_m x^(-5m/2)`, with `x = -t`, `b_0 = 1`, and
`2 b_m + sum_{i+j=m} b_i b_j = -(1/sqrt 6) ((25 (m-1)^2 - 1)/4) b_(m-1)`. For example `b_1 = 1/(8 sqrt 6)`, so
`y ≈ -sqrt(-t/6) - 1/(48 t^2)`. The series is truncated at its smallest term.

The mpmath reference starts from the asymptotic series at `z = ±iL` (`L = 30` or `40`) and integrates the
Taylor stepper to `0`, then along the real axis. Results agree at 60 and 80 digits and at both L:

- `y(0) = -0.18755430834049489383868175759544437`
- `y'(0) = 0.30490556026122885653410412498884554`

The literature values (Joshi and Kitaev 2001: -0.18755430834, 0.30490556026) agree to their quoted digits; the
differences are `4.9e-13` and `1.2e-12`. The first real pole is at `t_p = 2.38416876956881663929914585245`, with
`h_p = -0.0621357392261776408964901416401`. The reference also records:

- the real profile `y, y'` on `t = -20 .. 2` (step 1/4);
- `y(i s)` on `s = 0 .. 12` (step 1/2);
- the error of the asymptotic boundary data at `s`: `3.9e-11` at `s = 8`, `3.3e-14` at `s = 10`, and `1.9e-17` at
  `s = 12`. This is about 40 times the smallest term.

Why the BVP is on the imaginary axis: on the real axis the linearization about `-sqrt(-t/6)` oscillates. A
Dirichlet BVP on `[-T, 0]` therefore has a singular Jacobian at a sequence of interval lengths, about 23 of them for
`T = 20`, and Newton–Krylov is not well posed there. On `z = iLσ`, `σ in [-1, 1]`, the tritronquée asymptotics hold
at both ends (`|arg z| > 2π/5`), and the linearization is exponentially dichotomous. The problem
`y_σσ + 6 L^2 y^2 + i L^3 σ = 0`, with Dirichlet data from the series at `±iL`, is well posed. The Rust case solves
this BVP and integrates the real axis from its `(y(0), y'(0))`.

### Tolerances (case b)

- `y(0)`, `y'(0)` and `y(i s)`: `10 max(1, |v|) max(eps, 1e3 u)`. These values are O(1) and well conditioned in the
  data.
- The real profile and the first pole are computed from the implementation's own `(y(0), y'(0))`, so their
  tolerance is `10 (max(1, |v|) + |dv/dy0| max(1, |y0|) + |dv/dy0'| max(1, |y0'|)) max(eps, 1e3 u)`. The derivatives
  are mpmath finite differences.
- The first pole adds `10 G max(eps, 1e3 u)`, where `G` is the fit sensitivity at `|q| = 30`
  (`G_ts = 0.055`, `G_h = 1.5e5`). This is valid for an implementation that matches at `|q| <= 30`. At `|q| = 300`,
  `G_h` is `9e7` (`fit_sensitivity_q300`).

## Origin and license

The files in `arxiv-2608.12191/` are the ancillary files of arXiv:2608.12191 v2
(https://arxiv.org/abs/2608.12191v2). They are distributed under the license of this repository (the Battelle
BSD-style LICENSE at the repository root), with the permission of the author. Each file carries a header saying so,
with a `MODS:` line listing what was changed:

- `divisor_check.py` and `wall_map_multicore.py` add their own directory to `sys.path`, so that they import
  `stokes_cubic` under `python -I`.
- `wall-out.txt` has a local interpreter path replaced by `python3`.
- `requirements.txt` is pinned.

The rest of this directory is original to this repository, under the same LICENSE.
