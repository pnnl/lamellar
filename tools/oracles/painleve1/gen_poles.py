#!/usr/bin/env python3
"""Case (a): the seeded pole-to-pole trajectory of Painleve I, q'' = 6 q^2 + t, in mpmath -> reference/poles.json.

Seed: the pole datum (t*, h) = (a_seed / 2^(-1/5), 0), a_seed = -6.206794377 (the n = 1 zero of the lateral
determinant D(a) of arXiv:2608.12191 v2, sec. 9.4), three poles each way along the real axis, as in
`arxiv-2608.12191/divisor_check.py` (sec. 9.7). Every leg:

1. starts at t* + dir d0 (d0 = 0.25, as the paper's script) from the Laurent series of the current pole, of order
   M_HI (the truncation is checked to be below the working precision there);
2. Taylor-integrates along the real axis (`p1lib.TaylorStepper`, steps of a fixed fraction of the radius of
   convergence) until |q| > Q_STOP;
3. fits the next datum (t*, h) by Newton against the Laurent series, twice: order M_HI at the first point with
   |q| >= Q_FIT_HI, and order 14 (the paper's order) at the first point with |q| >= Q_STOP (D ~ Q_STOP^(-1/2),
   where the order-14 truncation is below the working precision); the two must agree;
4. checks the invariant: the D^0 coefficient of the Laurent series of H = q'^2/2 - 2 q^3 - t q is -14 h (series
   algebra), and the finite part of H computed from the integrated (q, q') at a third point (|q| ~ Q_CHECK, not the
   fit point), H(t) - sum_{k != 0} e_k D^k, equals -14 h.

Sensitivities (for the tolerances; README "Tolerances"): the 2 x 2 Jacobian of each leg's map (t*, h)_prev ->
(t*, h)_next, and of the datum with respect to a relative perturbation of the state (q, q') at the leg's matching
point, both by finite differences at the working precision (step 10^(-dps/2)).

Run twice, at dps and dps + 20; the reference is the higher-precision run and the difference of the two bounds
its error (stated per value). Usage: python3 -I -B gen_poles.py [--dps 60] [--out reference/poles.json]
"""
import argparse
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mpmath as mp  # noqa: E402

import p1lib as L  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
A_SEED = "-6.206794377"
NPOLES = 3
D0 = "0.25"
M_HI = 160
Q_FIT_HI = 30
Q_CHECK = 100
Q_STOP = 1e5


def leg(ts0, h0, direction, perturb=(0, 0)):
    """One leg from the pole (ts0, h0). Returns a dict with the next datum (both fits), the invariant checks and
    the matching point."""
    c, _, _ = L.laurent(ts0, h0, M_HI)
    d0 = mp.mpf(D0)
    tail = max(abs(c[k + 2]) * d0 ** k for k in range(M_HI - 5, M_HI + 1))
    if tail > mp.mpf(10) ** (-mp.mp.dps):
        raise RuntimeError(f"Laurent series not converged at d0: tail {tail}")
    t = ts0 + direction * d0
    q, p = L.laurent_eval(c, direction * d0)
    # the truncation error of the paper's order-14 series at the start point (relative)
    c14, _, _ = L.laurent(ts0, h0, 14)
    q14, p14 = L.laurent_eval(c14, direction * d0)
    start_err14 = max(abs(q14 - q) / abs(q), abs(p14 - p) / abs(p))
    q, p = q * (1 + perturb[0]), p * (1 + perturb[1])
    st = L.TaylorStepper()
    pts = []
    span = mp.mpf(0)
    while abs(q) < Q_STOP:
        t, q, p, rho, hh = st.step(t, q, p, mp.mpf(direction), mp.mpf(1))
        span += hh
        pts.append((t, q, p))
        if span > 60:
            return None
    first = lambda thr: next(x for x in pts if abs(x[1]) >= thr)  # noqa: E731
    tc, qc, pc = first(Q_FIT_HI)
    g = tc + direction / mp.sqrt(qc)
    ts_hi, h_hi, res_hi, it_hi = L.fit_pole(tc, qc, pc, g, 0, M_HI)
    tk, qk, pk = pts[-1]
    ts_14, h_14, res_14, _ = L.fit_pole(tk, qk, pk, tk + direction / mp.sqrt(qk), 0, 14)
    # invariant: series algebra, and the finite part of H from integrated data at a third point
    cn, _, _ = L.laurent(ts_hi, h_hi, M_HI)
    Hs = L.hamiltonian_series(cn, ts_hi)
    e0 = Hs[0][-Hs[1]]
    t3, q3, p3 = first(Q_CHECK)
    H3 = L.hamiltonian(t3, q3, p3)
    fin = H3 - L.series_eval(Hs, t3 - ts_hi, skip0=True)
    # the fit's sensitivity to a relative perturbation of (q, q') at the matching point
    return {
        "ts": ts_hi, "h": h_hi, "res": res_hi, "newton_iters": it_hi,
        "ts14": ts_14, "h14": h_14, "res14": res_14,
        "tc": tc, "qc": qc, "pc": pc, "D_fit": tc - ts_hi, "D_fit14": tk - ts_14,
        "e0_series": e0, "finite_H_integrated": fin, "D_check": t3 - ts_hi,
        "taylor_steps": st.steps, "pt_hi": (tc, qc, pc), "pt_300": first(300), "start_err14": start_err14,
    }


def fit_sensitivity(r, key="pt_hi"):
    """d(t*, h) / d(log q, log q') at a matching point (q -> q (1 + e)): the Laurent fit of order M_HI there."""
    delta = mp.mpf(10) ** (-mp.mp.dps // 2)
    base = (r["ts"], r["h"])
    tc, qc0, pc0 = r[key]
    cols = []
    for which in (0, 1):
        qc = qc0 * (1 + delta) if which == 0 else qc0
        pc = pc0 * (1 + delta) if which == 1 else pc0
        ts, h, _, _ = L.fit_pole(tc, qc, pc, base[0], base[1], M_HI)
        cols.append(((ts - base[0]) / delta, (h - base[1]) / delta))
    return [[cols[0][0], cols[1][0]], [cols[0][1], cols[1][1]]]


def leg_jacobian(ts0, h0, direction, base, start_state=False):
    """d(next datum) / d(previous datum), or (start_state) / d(log q, log q') at the leg's start point."""
    delta = mp.mpf(10) ** (-mp.mp.dps // 2)
    cols = []
    for which in (0, 1):
        dv = (delta if which == 0 else 0, delta if which == 1 else 0)
        if start_state:
            r = leg(ts0, h0, direction, perturb=dv)
        else:
            r = leg(ts0 + dv[0], h0 + dv[1], direction)
        cols.append(((r["ts"] - base["ts"]) / delta, (r["h"] - base["h"]) / delta))
    return [[cols[0][0], cols[1][0]], [cols[0][1], cols[1][1]]]


def track(dps, sens):
    L.set_precision(dps)
    ts0 = mp.mpf(A_SEED) / L.KA
    out = {"seed": (ts0, mp.mpf(0))}
    for direction in (-1, +1):
        ts, h = ts0, mp.mpf(0)
        for j in range(1, NPOLES + 1):
            t0 = time.time()
            r = leg(ts, h, direction)
            if r is None:
                raise RuntimeError("no pole within 60")
            if sens:
                r["J_leg"] = leg_jacobian(ts, h, direction, r)
                r["K_start"] = leg_jacobian(ts, h, direction, r, start_state=True)
                # the larger of the sensitivities at |q| = 30 and at the paper's matching point |q| = 300
                g30, g300 = fit_sensitivity(r, "pt_hi"), fit_sensitivity(r, "pt_300")
                r["G_fit"] = [[max(abs(g30[i][k]), abs(g300[i][k])) for k in range(2)] for i in range(2)]
                r["G_fit30"], r["G_fit300"] = g30, g300
            r["seconds"] = time.time() - t0
            out[direction * j] = r
            print(f"dps {dps} pole {direction * j:+d}: t* = {mp.nstr(r['ts'], 30)} h = {mp.nstr(r['h'], 30)} "
                  f"|t*14 - t*| = {mp.nstr(abs(r['ts14'] - r['ts']), 3)} |h14 - h| = {mp.nstr(abs(r['h14'] - r['h']), 3)} "
                  f"|e0 + 14h| = {mp.nstr(abs(r['e0_series'] + 14 * r['h']), 3)} "
                  f"|finH + 14h| = {mp.nstr(abs(r['finite_H_integrated'] + 14 * r['h']), 3)} "
                  f"steps {r['taylor_steps']} ({r['seconds']:.1f} s)", flush=True)
            ts, h = r["ts"], r["h"]
    return out


def matmul(a, b):
    return [[a[i][0] * b[0][j] + a[i][1] * b[1][j] for j in range(2)] for i in range(2)]


def norm_inf(a):
    return max(abs(a[i][0]) + abs(a[i][1]) for i in range(2))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dps", type=int, default=60)
    ap.add_argument("--out", default=os.path.join(HERE, "reference", "poles.json"))
    a = ap.parse_args()
    lo = track(a.dps, sens=False)
    hi = track(a.dps + 20, sens=True)
    poles = sorted(k for k in hi if k != "seed")
    cases = {}
    raw = {}
    for direction in (-1, +1):
        # chain of leg Jacobians from the seed outwards: P_{j <- k} = J_j ... J_{k+1}
        js = [direction * j for j in range(1, NPOLES + 1)]
        for n, j in enumerate(js):
            r, rl = hi[j], lo[j]
            amp = [mp.mpf(0), mp.mpf(0)]
            for k_i in range(n + 1):
                P = [[mp.mpf(1), mp.mpf(0)], [mp.mpf(0), mp.mpf(1)]]
                for m in range(k_i + 1, n + 1):
                    P = matmul(hi[js[m]]["J_leg"], P)
                # an error injected at the matching point of leg k, relative size eps in (q, q')
                Pa = [[abs(x) for x in row] for row in P]
                GK = [[hi[js[k_i]]["G_fit"][i][k] + abs(hi[js[k_i]]["K_start"][i][k]) for k in range(2)]
                      for i in range(2)]
                Mk = matmul(Pa, GK)
                amp[0] += abs(Mk[0][0]) + abs(Mk[0][1])
                amp[1] += abs(Mk[1][0]) + abs(Mk[1][1])
            err_ts = abs(r["ts"] - rl["ts"])
            err_h = abs(r["h"] - rl["h"])
            raw[j] = {"amp": amp, "err_ts": err_ts, "err_h": err_h}
            cases[f"pole_{'m' if j < 0 else 'p'}{abs(j)}"] = (j, r, rl, amp)
    ref = {"schema": "painleve1-oracle-1", "group": "poles", "provenance": L.provenance(
        ["tools/oracles/painleve1/gen_poles.py", "tools/oracles/painleve1/p1lib.py"]),
        "problem": {"equation": "q'' = 6 q^2 + t", "a_seed": A_SEED, "seed_ts": L.s40(hi["seed"][0]),
                    "seed_h": "0", "seed_rule": "t* = a_seed / 2^(-1/5) = 2^(1/5) a_seed", "d0": D0,
                    "laurent": "q = D^-2 - (t*/10) D^2 - (1/6) D^3 + h D^4 + ..., D = t - t*",
                    "invariant": "D^0 coefficient of H = q'^2/2 - 2 q^3 - t q at the pole = -14 h",
                    "dictionary": "a = 2^(-1/5) t*, b = -28 2^(-4/5) h (paper eq. 9.19)"},
           "method": {"dps": [a.dps, a.dps + 20], "laurent_order_fit": M_HI, "q_fit": Q_FIT_HI,
                      "q_check": Q_CHECK, "q_stop_order14_fit": Q_STOP,
                      "taylor_order": L.TaylorStepper().order},
           "cases": {}}
    for cid, (j, r, rl, amp) in cases.items():
        e_ts = max(abs(r["ts"] - rl["ts"]), abs(r["ts14"] - r["ts"]))
        e_h = max(abs(r["h"] - rl["h"]), abs(r["h14"] - r["h"]))
        a_j = L.KA * r["ts"]
        b_j = L.KB * r["h"]
        ref["cases"][cid] = {
            "kind": "pole_datum", "index": j,
            "ref_error": {"ts": L.f64(e_ts), "h": L.f64(e_h),
                          "derivation": "max of |dps vs dps+20| and |order-14 fit vs order-160 fit|"},
            "amplification": {"ts": L.f64(amp[0]), "h": L.f64(amp[1]),
                              "derivation": "A_j = sum_k |P_{j<-k}| (G_k + |K_k|) (row sums): G_k the sensitivity of "
                              "the leg-k fit to relative errors in (q, q') at its matching point (the larger at "
                              "|q| = 30 and 300), K_k that of the leg-k datum to relative errors in (q, q') at the "
                              "leg's start point, P_{j<-k} the product of the leg Jacobians J_{k+1} ... J_j"},
            "fields": {
                "ts": {"value": L.f64(r["ts"]), "value_str": L.s40(r["ts"]), "check": "abs_eps",
                       "tol_per_eps": L.f64(10 * amp[0]),
                       "vacuous_above": 0.1 * max(1.0, abs(float(r["ts"]))),
                       "derivation": "see README: tol = 10 A_j max(eps, 1e3 u)"},
                "h": {"value": L.f64(r["h"]), "value_str": L.s40(r["h"]), "check": "abs_eps",
                      "tol_per_eps": L.f64(10 * amp[1]),
                      "vacuous_above": 0.1 * max(1.0, abs(float(r["h"]))),
                      "derivation": "see README: tol = 10 A_j max(eps, 1e3 u)"},
                "a": {"value": L.f64(a_j), "value_str": L.s40(a_j), "check": "info",
                      "derivation": "a_j = 2^(-1/5) t*_j (paper eq. 9.19); not enforced"},
                "b": {"value": L.f64(b_j), "value_str": L.s40(b_j), "check": "info",
                      "derivation": "b_j = -28 2^(-4/5) h_j (paper eq. 9.19); not enforced"},
                "finite_H_plus_14h": {"value": 0.0, "check": "abs_eps_scaled", "tol_per_eps": 10.0,
                                      "scale_field": "H_scale",
                                      "derivation": "the implementation's finite part of H (H at its matching point "
                                      "minus the other terms of the Laurent series of H at its datum) plus 14 h. It is "
                                      "a difference of terms of size H_scale = q'^2/2 + 2|q|^3 + |t q| at the "
                                      "matching point (reported), so relative errors eps in (q, q') give about "
                                      "3 eps H_scale: tol = 10 max(eps, 1e3 u) H_scale. "
                                      "reference: |e0 + 14 h| = " + mp.nstr(abs(r["e0_series"] + 14 * r["h"]), 3)
                                      + " (series), " + mp.nstr(abs(r["finite_H_integrated"] + 14 * r["h"]), 3)
                                      + " (integrated data at D = " + mp.nstr(r["D_check"], 4) + ")"},
            },
            "detail": {"tc": L.s40(r["tc"]), "D_fit": L.s40(r["D_fit"]), "D_fit_order14": L.s40(r["D_fit14"]),
                       "fit_residual": L.f64(r["res"]), "newton_iters": r["newton_iters"],
                       "taylor_steps": r["taylor_steps"], "seconds": round(r["seconds"], 1),
                       "J_leg": [[L.f64(x) for x in row] for row in r["J_leg"]],
                       "K_start": [[L.f64(x) for x in row] for row in r["K_start"]],
                       "laurent14_start_relerr": L.f64(r["start_err14"]),
                       "G_fit_q30": [[L.f64(x) for x in row] for row in r["G_fit30"]],
                       "G_fit_q300": [[L.f64(x) for x in row] for row in r["G_fit300"]],
                       "e0_series_plus_14h": L.f64(r["e0_series"] + 14 * r["h"]),
                       "finite_H_integrated_plus_14h": L.f64(r["finite_H_integrated"] + 14 * r["h"])},
            "report": ["ts", "h", "finite_H_plus_14h", "H_scale"],
        }
    L.write_json(a.out, ref)
    print("wrote", a.out)


if __name__ == "__main__":
    main()
