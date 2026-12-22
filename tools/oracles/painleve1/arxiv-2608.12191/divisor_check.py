# Origin: ancillary files of arXiv:2608.12191 v2 (https://arxiv.org/abs/2608.12191v2), section numbers as in v2.
# Modified for this repository (this header; MODS below). Distributed under the license of this repository
# (the Battelle BSD-style LICENSE at the repository root), with the permission of the author.
# MODS: this header; stokes_cubic.py is found beside this file under `python -I` (see MOD below).
r"""
divisor_check.py -- the tau-divisor comparison (check (ii))
============================================================
Claim: poles of Painleve I solutions correspond, through the pole
limit of the SL-form Lax operator, to undeformed cubic oscillators
lying on the zero divisor of a lateral (skip) Stokes multiplier.

Method:
  1. sympy derives the PI pole Laurent series
       q(t) = D^{-2} - (t*/10) D^2 - (1/6) D^3 + h D^4 + ...,  D = t-t*,
     and verifies the pole-limit dictionary: the Hamiltonian
     H = q'^2/2 - 2q^3 - tq has finite part -14h at the pole, so the
     Lax potential degenerates to 4x^3 + 2 t* x - 28 h, i.e.
       a = 2^{-1/5} t*,   b = -28 * 2^{-4/5} h
     in the normalisation y'' = (x^3 + a x + b) y.
  2. A PI solution is seeded at the pole datum corresponding to the
     lateral-determinant zero (a_1, 0), integrated along the real
     axis; neighbouring poles are located and their data (t*_j, h_j)
     extracted by Newton against the Laurent series.
  3. Each (t*_j, h_j) is mapped to (a_j, b_j) and the five
     skip-Wronskian cancellation ratios are evaluated there
     (stokes_cubic.skip_ratios_batch: all 5 x (number of poles)
     Sibuya solves run in parallel threads).  The divisor statement
     predicts min_k r_k ~ 0 at every pole datum -- a codimension-two
     coincidence in (a,b) that validates dictionary and divisor at
     once.

The Painleve I integration (step 2) is a handful of short scipy
solves and stays in scipy; the Stokes data (step 3) are computed in
numba-compiled code.  --threads N sets the number of threads.

Requires: numpy, scipy, sympy, numba, and stokes_cubic.py in the same
directory.
"""
import numpy as np
import sympy as sp
from scipy.integrate import solve_ivp
from scipy.optimize import fsolve
import os as _os
import sys as _sys
# MOD: find stokes_cubic.py beside this file also under `python -I` (no script directory on sys.path)
_sys.path.insert(0, _os.path.dirname(_os.path.abspath(__file__)))
import stokes_cubic as sc  # noqa: E402

NSER = 14          # Laurent order
KA   = 2.0**(-0.2)             # a = KA * t*
KB   = -28.0 * 2.0**(-0.8)     # b = KB * h

# ----------------------------------------------------------------------
# 1. symbolic Laurent series and dictionary verification
# ----------------------------------------------------------------------
def build_series():
    D, ts, h = sp.symbols('Delta tstar h')
    cs = {-2: sp.Integer(1), 2: -ts/sp.Rational(10), 3: -sp.Rational(1, 6), 4: h}
    q = D**-2 + sum(c*D**k for k, c in cs.items() if k > 0)
    for k in range(5, NSER+1):
        ck = sp.symbols(f'c{k}')
        qt = q + ck*D**k
        eq = sp.expand(sp.diff(qt, D, 2) - 6*qt**2 - (ts + D))
        coef = eq.coeff(D, k-2)
        sol = sp.solve(coef, ck)[0]
        cs[k] = sp.simplify(sol)
        q = q + cs[k]*D**k
    # dictionary check: finite part of H = q'^2/2 - 2q^3 - (ts+D) q
    H = sp.expand(sp.diff(q, D)**2/2 - 2*q**3 - (ts + D)*q)
    H0 = sp.simplify(H.coeff(D, 0))
    assert sp.simplify(H0 + 14*h) == 0, f"dictionary check failed: H0 = {H0}"
    print("[dict] finite part of Hamiltonian = -14 h  (so V -> 4x^3+2t*x-28h)  OK")
    qf  = sp.lambdify((D, ts, h), q, 'numpy')
    qpf = sp.lambdify((D, ts, h), sp.diff(q, D), 'numpy')
    return qf, qpf

QF, QPF = build_series()

# ----------------------------------------------------------------------
# 2. PI integration and pole-datum extraction
# ----------------------------------------------------------------------
def rhs(t, y):
    return [y[1], 6.0*y[0]**2 + t]

def pole_datum(t_c, q_c, qp_c, guess_t):
    """Newton-match (q, q') at t_c to the Laurent series -> (t*, h)."""
    def F(z):
        ts, h = z
        d = t_c - ts
        return [QF(d, ts, h) - q_c, QPF(d, ts, h) - qp_c]
    sol = fsolve(F, [guess_t, 0.0], full_output=True, xtol=1e-13)
    z, info, ier, msg = sol
    res = max(abs(v) for v in F(z))
    return z[0], z[1], res/max(1.0, abs(q_c))

def next_pole(ts0, h0, direction, dstart=0.25):
    """Integrate away from the pole (ts0, h0) in the given direction
    (+1 or -1) and extract the datum of the next pole encountered."""
    d0 = direction*dstart
    t0 = ts0 + d0
    y0 = [QF(d0, ts0, h0), QPF(d0, ts0, h0)]
    blow = lambda t, y: abs(y[0]) - 3.0e2
    blow.terminal, blow.direction = True, 1
    solv = solve_ivp(rhs, [t0, t0 + direction*60.0], y0, method='DOP853',
                     rtol=1e-12, atol=1e-12, events=blow, max_step=0.02)
    if not solv.t_events[0].size:
        return None
    t_c = solv.t_events[0][0]
    q_c, qp_c = solv.y_events[0][0]
    # the pole lies just beyond t_c in the integration direction
    ts, h, res = pole_datum(t_c, q_c, qp_c, t_c + direction*0.05)
    return ts, h, res

# ----------------------------------------------------------------------
# 3. the comparison
# ----------------------------------------------------------------------
def run(a_seed=-6.206794377, npoles=3):
    ts0, h0 = a_seed/KA, 0.0
    print(f"\nseed pole: t* = {ts0:.9f}  h = 0   <->  (a, b) = ({a_seed}, 0)")
    print(f"{'j':>3} {'t*_j':>15} {'h_j':>15} {'fitres':>8} "
          f"{'a_j':>12} {'b_j':>12} {'min_k r_k':>10}  ratios")
    data = []
    for direction in (-1, +1):
        ts, h = ts0, h0
        for j in range(1, npoles+1):
            out = next_pole(ts, h, direction)
            if out is None:
                break
            ts, h, res = out
            data.append((direction*j, ts, h, res))
    rows = sorted(data, key=lambda r: r[1])
    avals = np.array([KA*ts for _, ts, _, _ in rows], dtype=np.complex128)
    bvals = np.array([KB*h for _, _, h, _ in rows], dtype=np.complex128)
    ratios = sc.skip_ratios_batch(avals, bvals)
    for (j, ts, h, res), r in zip(rows, ratios):
        a, b = KA*ts, KB*h
        mk = min(r)
        print(f"{j:>3} {ts:>15.9f} {h:>15.9f} {res:>8.1e} "
              f"{a:>12.7f} {b:>12.7f} {mk:>10.2e}  "
              + " ".join(f"{x:.1e}" for x in r))
    print("\nInterpretation: min_k r_k ~ 0 at every PI pole datum means the")
    print("pole lands on the zero divisor of a skip Stokes multiplier: the")
    print("tau divisor coincides with the assembled determinant divisor.")

if __name__ == "__main__":
    import sys
    sc.set_threads_from_argv(sys.argv)
    run()
