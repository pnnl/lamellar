#!/usr/bin/env python3
"""Case (b): the real tritronquee solution of Painleve I, y'' = 6 y^2 + t, y ~ -sqrt(-t/6) as t -> -inf (no
oscillation), in mpmath -> reference/tritronquee.json.

Method:
1. The asymptotic series y ~ -sqrt(x/6) sum_m b_m x^{-5m/2}, x = -t (`p1lib.asym_coeffs`, exact recursion), optimally
   truncated (summed to its smallest term), gives (y, y') at t = -L; its error is about the smallest term
   (exp(-c L^{5/4})), below 10^-80 for L >= 30.
2. Taylor integration (`p1lib.TaylorStepper`) from t = -L along the real axis: the profile on [-20, 2] (step 1/4),
   y(0), y'(0), and on to the first real pole, whose datum (t_p, h_p) is fitted against the Laurent series (order
   160) as in gen_poles.py. The linearization about -sqrt(-t/6) is oscillatory (y'' ~ -12 sqrt(-t/6) dy), so errors
   in the data at -L stay of their size: the integration from -L is well conditioned.
3. The same solution along the imaginary axis z = i s (where -sqrt(-z/6) still holds: the pole-free sector is
   |arg z| > 2 pi / 5), integrated from (y(0), y'(0)) to s = 12, with y(i s) and dy/dz on s = 0, 1/2, ..., 12; and the
   error of the optimally truncated asymptotic series there (the boundary data of the Rust BVP on [-iL, iL]).
   y(-i s) = conj y(i s) (a real solution).
Runs at dps and dps + 20 and from L = 30 and L = 40: the differences bound the reference error.

Usage: python3 -I -B gen_tritronquee.py [--dps 60] [--out reference/tritronquee.json]
"""
import argparse
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mpmath as mp  # noqa: E402

import p1lib as L  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
# Joshi and Kitaev (2001), Stud. Appl. Math. 107, 253-291: the tritronquee initial values, quoted to 11 digits
LIT_Y0 = "-0.18755430834"
LIT_YP0 = "0.30490556026"
PROFILE = [mp.mpf(k) / 4 for k in range(-80, 9)]      # t = -20 .. 2 step 1/4
IMAG = [mp.mpf(k) / 2 for k in range(0, 25)]          # s = 0 .. 12 step 1/2
M_HI = 160


def solve(dps, Lstart):
    L.set_precision(dps)
    b = L.asym_coeffs(400)
    t = -mp.mpf(Lstart)
    y, yp, small, used = L.asym_eval(t, b)
    st = L.TaylorStepper()
    prof = {}
    for tp in PROFILE:
        y, yp = st.integrate(t, y, yp, tp)
        t = tp
        prof[tp] = (y, yp)
    y0, yp0 = prof[mp.mpf(0)]
    # on to the first real pole: |y| > 1e5
    st2 = L.TaylorStepper()
    pts = []
    while abs(y) < 1e5:
        t, y, yp, _, _ = st2.step(t, y, yp, mp.mpf(1), mp.mpf(1))
        pts.append((t, y, yp))
    tc, qc, pc = next(x for x in pts if abs(x[1]) >= 30)
    tsp, hp, res, _ = L.fit_pole(tc, qc, pc, tc + 1 / mp.sqrt(qc), 0, M_HI)
    # imaginary axis from 0
    st3 = L.TaylorStepper()
    z = mp.mpc(0)
    w, wp = mp.mpc(y0), mp.mpc(yp0)
    imag = {}
    for s in IMAG:
        zt = mp.mpc(0, s)
        w, wp = st3.integrate(z, w, wp, zt)
        z = zt
        ya, ypa, sm, nu = L.asym_eval(zt, b) if s > 0 else (None, None, None, None)
        imag[s] = (w, wp, ya, ypa, sm, nu)
    return {"y0": y0, "yp0": yp0, "prof": prof, "pole": (tsp, hp, res), "imag": imag,
            "start_small_term": small, "start_terms": used, "steps": st.steps + st2.steps + st3.steps}


def from_origin(y0, yp0):
    """The real profile (t <= 0 backward from 0, t > 0 forward) and the first pole datum, from (y(0), y'(0))."""
    prof = {}
    st = L.TaylorStepper()
    t, y, yp = mp.mpf(0), y0, yp0
    for tp in sorted((x for x in PROFILE if x <= 0), reverse=True):
        y, yp = st.integrate(t, y, yp, tp)
        t = tp
        prof[tp] = (y, yp)
    t, y, yp = mp.mpf(0), y0, yp0
    for tp in sorted(x for x in PROFILE if x > 0):
        y, yp = st.integrate(t, y, yp, tp)
        t = tp
        prof[tp] = (y, yp)
    pts = []
    while abs(y) < 1e5:
        t, y, yp, _, _ = st.step(t, y, yp, mp.mpf(1), mp.mpf(1))
        pts.append((t, y, yp))
    tc, qc, pc = next(x for x in pts if abs(x[1]) >= 30)
    tsp, hp, _, _ = L.fit_pole(tc, qc, pc, tc + 1 / mp.sqrt(qc), 0, M_HI)
    return prof, (tsp, hp)


def sensitivities(y0, yp0):
    """d(profile values, t_p, h_p) / d(y(0), y'(0)), by finite differences (step 10^(-dps/2))."""
    delta = mp.mpf(10) ** (-mp.mp.dps // 2)
    base = from_origin(y0, yp0)
    pert = [from_origin(y0 + delta, yp0), from_origin(y0, yp0 + delta)]
    def d(f):
        return [abs(f(pp) - f(base)) / delta for pp in pert]
    out = {"prof": {t: (d(lambda r, t=t: r[0][t][0]), d(lambda r, t=t: r[0][t][1])) for t in PROFILE},
           "ts": d(lambda r: r[1][0]), "h": d(lambda r: r[1][1])}
    return out


def fit_sensitivity(y0, yp0):
    """Row sums of d(t_p, h_p) / d(log q, log q') at the matching points |q| >= 30 and |q| >= 300 of the first
    pole, {30: [G_ts, G_h], 300: [...]}: an implementation's own integration error at its matching point, relative
    eps in (q, q'), moves its fitted datum by up to this times eps (as G_k in gen_poles.py). G_h grows with |q|."""
    delta = mp.mpf(10) ** (-mp.mp.dps // 2)
    st = L.TaylorStepper()
    t, y, yp = mp.mpf(0), y0, yp0
    pts = []
    while abs(y) < 1e5:
        t, y, yp, _, _ = st.step(t, y, yp, mp.mpf(1), mp.mpf(1))
        pts.append((t, y, yp))
    out = {}
    for qm in (30, 300):
        tc, qc0, pc0 = next(x for x in pts if abs(x[1]) >= qm)
        base = L.fit_pole(tc, qc0, pc0, tc + 1 / mp.sqrt(qc0), 0, M_HI)
        cols = []
        for which in (0, 1):
            qc = qc0 * (1 + delta) if which == 0 else qc0
            pc = pc0 * (1 + delta) if which == 1 else pc0
            r = L.fit_pole(tc, qc, pc, base[0], base[1], M_HI)
            cols.append((abs(r[0] - base[0]) / delta, abs(r[1] - base[1]) / delta))
        out[qm] = [float(cols[0][k] + cols[1][k]) for k in (0, 1)]
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dps", type=int, default=60)
    ap.add_argument("--out", default=os.path.join(HERE, "reference", "tritronquee.json"))
    a = ap.parse_args()
    runs = {}
    for dps, Ls in ((a.dps, 40), (a.dps + 20, 30), (a.dps + 20, 40)):
        t0 = time.time()
        runs[(dps, Ls)] = r = solve(dps, Ls)
        print(f"dps {dps} L {Ls}: y(0) = {mp.nstr(r['y0'], 35)} y'(0) = {mp.nstr(r['yp0'], 35)} "
              f"pole t_p = {mp.nstr(r['pole'][0], 30)} h_p = {mp.nstr(r['pole'][1], 30)} "
              f"(start: smallest term {mp.nstr(r['start_small_term'], 3)}, {r['start_terms']} terms; "
              f"{r['steps']} steps, {time.time() - t0:.1f} s)", flush=True)
    hi = runs[(a.dps + 20, 40)]
    e_dps = lambda f: abs(f(hi) - f(runs[(a.dps, 40)]))  # noqa: E731
    e_L = lambda f: abs(f(hi) - f(runs[(a.dps + 20, 30)]))  # noqa: E731
    err = lambda f: max(e_dps(f), e_L(f))  # noqa: E731
    lit = {"y0": mp.mpf(LIT_Y0), "yp0": mp.mpf(LIT_YP0)}
    print(f"literature: |y(0) - JK| = {mp.nstr(abs(hi['y0'] - lit['y0']), 3)}, "
          f"|y'(0) - JK| = {mp.nstr(abs(hi['yp0'] - lit['yp0']), 3)}")
    floor = L.f64(1e3 * L.U)
    sens = sensitivities(hi["y0"], hi["yp0"])
    g_all = fit_sensitivity(hi["y0"], hi["yp0"])
    g_fit = g_all[30]
    print(f"first pole: fit sensitivity row sums (t_p, h_p) at |q| = 30: {g_fit[0]:.3e} {g_fit[1]:.3e}; "
          f"at |q| = 300: {g_all[300][0]:.3e} {g_all[300][1]:.3e}")
    sy0, syp0 = max(1.0, abs(float(hi["y0"]))), max(1.0, abs(float(hi["yp0"])))

    def per_prop(v, dv):
        """10 (max(1, |v|) + |dv/dy0| max(1, |y0|) + |dv/dy0'| max(1, |y0'|)): an implementation that integrates
        from its own (y(0), y'(0)) with relative errors eps, plus its integrator's own relative error eps."""
        return 10.0 * (max(1.0, abs(float(v))) + float(dv[0]) * sy0 + float(dv[1]) * syp0)

    def fld(v, e, why, per=10.0):
        return {"value": L.f64(v), "value_str": L.s40(v), "ref_error": L.f64(e), "check": "abs_eps",
                "tol_per_eps": per * max(1.0, abs(float(v))), "derivation": why}

    why0 = ("tol = 10 max(1, |value|) max(eps, 1e3 u): eps is the implementation's stated relative accuracy (its "
            "discretization error estimate); y(0) and y'(0) are O(1) and well conditioned in the data (README)")
    why_pole = ("as the profile, plus 10 G max(eps, 1e3 u): G the row sum of the fit's sensitivity to relative "
                "errors in (q, q') at the matching point |q| = 30, as G_k of the pole chain; valid for an "
                "implementation that matches at |q| <= 30 (G_h grows with |q|: fit_sensitivity_q300)")
    why_prop = ("computed from the implementation's own (y(0), y'(0)): tol = 10 (max(1, |v|) + |dv/dy(0)| "
                "max(1, |y(0)|) + |dv/dy'(0)| max(1, |y'(0)|)) max(eps, 1e3 u), the derivatives by finite differences "
                "in mpmath (README)")
    cases = {
        "tritronquee_origin": {
            "kind": "initial_values",
            "literature": {"source": "Joshi and Kitaev 2001 (Stud. Appl. Math. 107)", "y0": LIT_Y0, "yp0": LIT_YP0,
                           "diff_y0": L.f64(hi["y0"] - lit["y0"]), "diff_yp0": L.f64(hi["yp0"] - lit["yp0"])},
            "fields": {"y0": fld(hi["y0"], err(lambda r: r["y0"]), why0),
                       "yp0": fld(hi["yp0"], err(lambda r: r["yp0"]), why0)},
            "report": ["y0", "yp0"],
        },
        "tritronquee_first_pole": {
            "kind": "pole_datum",
            "fields": {"ts": dict(fld(hi["pole"][0], err(lambda r: r["pole"][0]), why_prop + "; " + why_pole),
                                  tol_per_eps=per_prop(hi["pole"][0], sens["ts"]) + 10.0 * g_fit[0],
                                  fit_sensitivity_q30=g_fit[0], fit_sensitivity_q300=g_all[300][0]),
                       "h": dict(fld(hi["pole"][1], err(lambda r: r["pole"][1]), why_prop + "; " + why_pole),
                                 tol_per_eps=per_prop(hi["pole"][1], sens["h"]) + 10.0 * g_fit[1],
                                 fit_sensitivity_q30=g_fit[1], fit_sensitivity_q300=g_all[300][1])},
            "report": ["ts", "h"],
        },
        "tritronquee_real_profile": {
            "kind": "profile",
            "t": [float(t) for t in PROFILE],
            "fields": {"y": {"value": [L.f64(hi["prof"][t][0]) for t in PROFILE],
                             "value_str": [L.s40(hi["prof"][t][0]) for t in PROFILE],
                             "ref_error": L.f64(max(err(lambda r, t=t: r["prof"][t][0]) for t in PROFILE)),
                             "check": "abs_eps_list",
                             "tol_per_eps": [per_prop(hi["prof"][t][0], sens["prof"][t][0]) for t in PROFILE],
                             "derivation": "y(t) on t = -20 .. 2 step 1/4; " + why_prop},
                       "yp": {"value": [L.f64(hi["prof"][t][1]) for t in PROFILE],
                              "value_str": [L.s40(hi["prof"][t][1]) for t in PROFILE],
                              "ref_error": L.f64(max(err(lambda r, t=t: r["prof"][t][1]) for t in PROFILE)),
                              "check": "abs_eps_list",
                              "tol_per_eps": [per_prop(hi["prof"][t][1], sens["prof"][t][1]) for t in PROFILE],
                              "derivation": "y'(t) on the same points; " + why_prop}},
            "report": ["y", "yp"],
        },
        "tritronquee_imag_axis": {
            "kind": "profile_complex",
            "s": [float(s) for s in IMAG],
            "symmetry": "y(-i s) = conj y(i s); dy/dz(-i s) = conj dy/dz(i s)",
            "fields": {"y": {"value": [L.f64(hi["imag"][s][0]) for s in IMAG],
                             "value_str": [L.s40(hi["imag"][s][0]) for s in IMAG],
                             "ref_error": L.f64(max(err(lambda r, s=s: r["imag"][s][0]) for s in IMAG)),
                             "check": "abs_eps_list",
                             "tol_per_eps": [10.0 * max(1.0, abs(complex(L.f64(hi["imag"][s][0])["re"],
                                                                         L.f64(hi["imag"][s][0])["im"])))
                                             for s in IMAG],
                             "derivation": "y(z) at z = i s, s = 0 .. 12 step 1/2 (complex: |got - ref|); " + why0},
                       "dydz": {"value": [L.f64(hi["imag"][s][1]) for s in IMAG],
                                "value_str": [L.s40(hi["imag"][s][1]) for s in IMAG],
                                "check": "info", "derivation": "dy/dz at the same points; not enforced"}},
            "asymptotic_bc_error": {f"{float(s):g}": {"abs_err_y": L.f64(abs(hi["imag"][s][2] - hi["imag"][s][0])),
                                                      "smallest_term": L.f64(hi["imag"][s][4]),
                                                      "terms": hi["imag"][s][5]}
                                    for s in IMAG if s > 0},
            "report": ["y"],
        },
    }
    ref = {"schema": "painleve1-oracle-1", "group": "tritronquee",
           "provenance": L.provenance(["tools/oracles/painleve1/gen_tritronquee.py",
                                       "tools/oracles/painleve1/p1lib.py"]),
           "problem": {"equation": "y'' = 6 y^2 + t", "branch": "y ~ -sqrt(-t/6) (1 + sum_m b_m (-t)^(-5m/2)), "
                       "t -> -inf, principal branches; b_1 = 1/(8 sqrt 6), i.e. y ~ -sqrt(-t/6) - 1/(48 t^2)",
                       "asym_b": [L.s40(x) for x in L.asym_coeffs(8)]},
           "method": {"dps": [a.dps, a.dps + 20], "L_start": [30, 40], "laurent_order_fit": M_HI,
                      "u_floor": floor},
           "cases": cases}
    L.write_json(a.out, ref)
    print("wrote", a.out)
    for s in IMAG:
        if s > 0 and s == int(s):
            e = hi["imag"][s]
            print(f"  imag axis s = {float(s):4.1f}: |y_asym - y| = {mp.nstr(abs(e[2] - e[0]), 3)} "
                  f"(smallest term {mp.nstr(e[4], 3)}, {e[5]} terms)")


if __name__ == "__main__":
    main()
