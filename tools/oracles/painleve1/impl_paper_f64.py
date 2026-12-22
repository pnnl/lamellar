#!/usr/bin/env python3
"""The paper's float64 pole tracking, in the results format of check.py.

Variant `paper`: arxiv-2608.12191/divisor_check.py as published: scipy DOP853 (rtol = atol), max_step 0.02, blow-up
event |q| = 300, the order-14 Laurent series both for the restart at d0 = 0.25 from each pole and for the fit
(fsolve). Variant `order30`: the same, with an order-30 Laurent series (float64 recursion) for the restart and the
fit. Each variant runs at the integrator tolerances --rtols.

The stated eps of a run (check.py scales the tolerances with it) is max(rtol, e_start), e_start the relative
truncation error of the restart series at d0, estimated by the run itself against an order-60 float64 series
(largest over the legs).

Usage: python3 -I -B impl_paper_f64.py [--outdir DIR] [--rtols 1e-12,1e-10,1e-8]
Writes results-<variant>-f64-rtol<r>.json; the paper's own setting is results-paper-f64.json. Set NUMBA_CACHE_DIR to a
scratch directory (divisor_check imports stokes_cubic, which compiles numba code).
"""
import argparse
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "arxiv-2608.12191"))
import numpy as np  # noqa: E402
from scipy.integrate import solve_ivp  # noqa: E402
from scipy.optimize import fsolve  # noqa: E402

import divisor_check as dc  # noqa: E402

A_SEED = -6.206794377


def laurent(ts, h, M):
    """c[k + 2] = c_k, k = -2..M (float64; the recursion of p1lib.laurent)."""
    c = np.zeros(M + 3)
    c[0] = 1.0
    for k in range(-1, M + 1):
        if k == 4:
            c[6] = h
            continue
        s = sum(c[i + 2] * c[k - i] for i in range(-1, k) if k - 2 - i >= -1)
        c[k + 2] = (6 * s + (ts if k == 2 else 0) + (1 if k == 3 else 0)) / (k * (k - 1) - 12)
    return c


def lev(c, D):
    k = np.arange(-2, len(c) - 2, dtype=float)
    return float(np.sum(c * D ** k)), float(np.sum(k * c * D ** (k - 1)))


def series(order):
    """(q, q') evaluators of the restart / fit series: the paper's sympy order-14 series, or the float recursion."""
    if order == 14:
        return (lambda d, ts, h: (dc.QF(d, ts, h), dc.QPF(d, ts, h)))
    return (lambda d, ts, h: lev(laurent(ts, h, order), d))


def next_pole(ts0, h0, direction, rtol, order, dstart=0.25):
    ev = series(order)
    d0 = direction * dstart
    t0 = ts0 + d0
    y0 = list(ev(d0, ts0, h0))
    q60, p60 = lev(laurent(ts0, h0, 60), d0)
    e_start = max(abs(y0[0] - q60) / abs(q60), abs(y0[1] - p60) / abs(p60))
    blow = lambda t, y: abs(y[0]) - 3.0e2  # noqa: E731
    blow.terminal, blow.direction = True, 1
    sol = solve_ivp(dc.rhs, [t0, t0 + direction * 60.0], y0, method='DOP853',
                    rtol=rtol, atol=rtol, events=blow, max_step=0.02)
    t_c = sol.t_events[0][0]
    q_c, qp_c = sol.y_events[0][0]
    if order == 14:
        ts, h, res = dc.pole_datum(t_c, q_c, qp_c, t_c + direction * 0.05)
    else:
        def F(z):
            q, p = ev(t_c - z[0], z[0], z[1])
            return [q - q_c, p - qp_c]
        z = fsolve(F, [t_c + direction * 0.05, 0.0], xtol=1e-13)
        ts, h = z
        res = max(abs(v) for v in F(z)) / max(1.0, abs(q_c))
    return ts, h, res, (t_c, q_c, qp_c), e_start


def run(rtol, order):
    ts0, h0 = A_SEED / dc.KA, 0.0
    res, e_max = {}, 0.0
    for direction in (-1, +1):
        ts, h = ts0, h0
        for j in range(1, 4):
            ts, h, r, (tc, qc, pc), e = next_pole(ts, h, direction, rtol, order)
            e_max = max(e_max, e)
            res[f"pole_{'m' if direction < 0 else 'p'}{j}"] = {"ts": float(ts), "h": float(h), "fit_residual": float(r),
                                                              "tc": float(tc), "qc": float(qc), "pc": float(pc),
                                                              "start_relerr": e}
    return res, e_max


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--outdir", default=HERE)
    ap.add_argument("--rtols", default="1e-12,1e-10,1e-8")
    a = ap.parse_args()
    for variant, order in (("paper", 14), ("order30", 30)):
        for rt in (float(x) for x in a.rtols.split(",")):
            res, e_start = run(rt, order)
            for v in res.values():
                # the finite part of H at the pole from the data at the matching point (order-60 series of H)
                c = laurent(v["ts"], v["h"], 60)
                D = v["tc"] - v["ts"]
                Hn = v["pc"] ** 2 / 2 - 2 * v["qc"] ** 3 - v["tc"] * v["qc"]
                v["finite_H_plus_14h"] = float(Hn - h_rest(c, v["ts"], D) + 14 * v["h"])
                v["H_scale"] = float(v["pc"] ** 2 / 2 + 2 * abs(v["qc"]) ** 3 + abs(v["tc"] * v["qc"]))
            name = "results-paper-f64.json" if (variant == "paper" and rt == 1e-12) else \
                f"results-{variant}-f64-rtol{rt:.0e}.json"
            out = os.path.join(a.outdir, name)
            with open(out, "w") as f:
                json.dump({"implementation": {
                    "name": f"arXiv:2608.12191 v2 divisor_check.py, variant {variant} (scipy DOP853, fsolve; "
                            f"order-{order} Laurent restart and fit)",
                    "precision": "f64", "rtol": rt, "start_relerr": e_start, "eps": max(rt, e_start),
                    "numpy": np.__version__}, "results": res}, f, indent=1)
                f.write("\n")
            print(f"wrote {out} (eps = max(rtol {rt:.0e}, restart truncation {e_start:.1e}))")
            for k, v in res.items():
                print(f"  {variant} rtol {rt:.0e} {k}: t* = {v['ts']:.15f} h = {v['h']:.15f} "
                      f"finH+14h = {v['finite_H_plus_14h']:.2e}")


def h_rest(c, ts, D):
    """The Laurent series of H = q'^2/2 - 2 q^3 - t q at the pole, without its D^0 term, at D (float64)."""
    M = len(c) - 3
    k = np.arange(-2, M + 1)
    n = 3 * M + 7
    q = np.zeros(n)
    q[: M + 3] = c                                   # index i <-> D^(i - 2)
    p = np.zeros(n)
    p[: M + 3] = k * c                               # q', index i <-> D^(i - 3)
    pp = np.convolve(p, p)[:n]                       # index i <-> D^(i - 6)
    q3 = np.convolve(np.convolve(q, q)[:n], q)[:n]   # index i <-> D^(i - 6)
    Hc = np.zeros(n)
    Hc += pp / 2 - 2 * q3
    Hc[4:] -= ts * q[: n - 4]                        # t* q: D^(i - 2) -> index i + 4
    Hc[5:] -= q[: n - 5]                             # D q: D^(i - 1) -> index i + 5
    powers = np.arange(-6, n - 6, dtype=float)
    keep = (powers != 0) & (powers <= M - 6)         # the complete terms only
    return float(np.sum(Hc[keep] * D ** powers[keep]))


if __name__ == "__main__":
    main()
