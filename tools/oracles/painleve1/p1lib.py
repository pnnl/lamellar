"""Shared code of the Painleve I oracles: PI as q'' = 6 q^2 + t, in mpmath at a chosen precision.

- `taylor_coeffs` / `TaylorStepper`: the Taylor series of a solution at a regular point, from the exact recursion
  (n + 2)(n + 1) a_{n+2} = 6 sum_{i+j=n} a_i a_j + [n = 0] t0 + [n = 1], and a stepper that takes steps of a
  fixed fraction of the estimated radius of convergence (real or complex directions).
- `laurent`: the Laurent series q = sum_{k >= -2} c_k D^k (D = t - t*) at a pole with datum (t*, h), any order,
  with the derivatives of every c_k with respect to t* and h (forward mode), from
  (k(k-1) - 12) c_k = 6 sum'_{i+j=k-2} c_i c_j + [k = 2] t* + [k = 3] (the pairs with c_{-2} c_k excluded).
- `fit_pole`: Newton for (t*, h) from (q, q') at a point near the pole, against the Laurent series of order M.
- `hamiltonian_series`: the Laurent series of H = q'^2/2 - 2 q^3 - t q at the pole; its D^0 coefficient is -14 h.
- `asym_coeffs` / `asym_eval`: the tritronquee asymptotic series y ~ -sqrt(x/6) (1 + sum_n b_n x^{-5n/2}), x = -t,
  with optimal truncation (stop at the smallest term) and its error estimate (the smallest term).
- JSON helpers: numbers as floats plus their 40-digit strings.
"""
import json
import os
import platform

import mpmath as mp

U = 2.0 ** -53            # unit roundoff of binary64
KA = None                 # set by set_precision: 2^(-1/5) (a = KA t*), paper eq. (9.19)
KB = None                 # -28 2^(-4/5) (b = KB h)


def set_precision(dps):
    global KA, KB
    mp.mp.dps = dps
    KA = mp.mpf(2) ** (-mp.mpf(1) / 5)
    KB = -28 * mp.mpf(2) ** (-mp.mpf(4) / 5)


# ------------------------------------------------------------------------------------------------ Taylor stepping

def taylor_coeffs(t0, q0, p0, order):
    """Taylor coefficients a_0..a_order of the solution through (t0, q0, q'(t0) = p0); t0, q0, p0 may be complex."""
    a = [q0, p0]
    for n in range(0, order - 1):
        s = mp.fsum(a[i] * a[n - i] for i in range(n + 1))
        rhs = 6 * s + (t0 if n == 0 else 0) + (1 if n == 1 else 0)
        a.append(rhs / ((n + 2) * (n + 1)))
    return a


def radius_estimate(a):
    """Radius of convergence from the last coefficients (min over the last 6 of |a_n|^(-1/n), ignoring zeros)."""
    n = len(a) - 1
    est = []
    for k in range(n - 5, n + 1):
        if a[k] != 0:
            est.append(abs(a[k]) ** (-mp.mpf(1) / k))
    return min(est) if est else mp.inf


class TaylorStepper:
    """Integrate q'' = 6 q^2 + t along t(s) = t0 + s e (|e| = 1, s >= 0), with Taylor steps of length theta * rho
    (rho the estimated radius of convergence at the current point). theta = 10^(-(dps + 8) / order) makes the
    truncation of each step ~(theta)^order below the working precision."""

    def __init__(self, order=None):
        self.order = order or max(40, int(2.2 * mp.mp.dps))
        self.theta = mp.mpf(10) ** (-(mp.mp.dps + 8) / mp.mpf(self.order))
        self.steps = 0

    def step(self, t, q, p, e, hmax):
        a = taylor_coeffs(t, q, p, self.order)
        rho = radius_estimate(a)
        h = min(self.theta * rho, hmax)
        z = h * e
        qn = mp.polyval(a[::-1], z)
        pn = mp.polyval([k * a[k] for k in range(len(a) - 1, 0, -1)], z)
        self.steps += 1
        return t + z, qn, pn, rho, h

    def integrate(self, t, q, p, t1):
        """From t to t1 along the straight segment (t1 may be complex)."""
        d = t1 - t
        L = abs(d)
        if L == 0:
            return q, p
        e = d / L
        s = mp.mpf(0)
        while s < L:
            hmax = L - s
            tn, q, p, _, h = self.step(t, q, p, e, hmax)
            s += h
            t = tn if s < L else t1
        return q, p


# ------------------------------------------------------------------------------------------------ Laurent series

def laurent(ts, h, M):
    """c[k + 2] = c_k for k = -2..M, and its derivatives dts[k + 2] = dc_k/dt*, dh[k + 2] = dc_k/dh."""
    c = [mp.mpf(0)] * (M + 3)
    dt = [mp.mpf(0)] * (M + 3)
    dh = [mp.mpf(0)] * (M + 3)
    c[0] = mp.mpf(1)
    for k in range(-1, M + 1):
        if k == 4:
            c[k + 2], dt[k + 2], dh[k + 2] = h, mp.mpf(0), mp.mpf(1)
            continue
        s = sd = sh = mp.mpf(0)
        for i in range(-1, k):          # i + j = k - 2, i, j >= -1 (the pairs with c_{-2} c_k are on the left)
            j = k - 2 - i
            if j < -1:
                continue
            s += c[i + 2] * c[j + 2]
            sd += dt[i + 2] * c[j + 2] + c[i + 2] * dt[j + 2]
            sh += dh[i + 2] * c[j + 2] + c[i + 2] * dh[j + 2]
        den = k * (k - 1) - 12
        c[k + 2] = (6 * s + (ts if k == 2 else 0) + (1 if k == 3 else 0)) / den
        dt[k + 2] = (6 * sd + (1 if k == 2 else 0)) / den
        dh[k + 2] = 6 * sh / den
    return c, dt, dh


def laurent_eval(c, D):
    """(q, q') of the series c at offset D."""
    q = mp.mpf(0)
    p = mp.mpf(0)
    for idx, ck in enumerate(c):
        k = idx - 2
        if ck == 0:
            continue
        q += ck * D ** k
        p += k * ck * D ** (k - 1)
    return q, p


def fit_pole(tc, qc, pc, ts0, h0, M, tol=None, maxit=60):
    """Newton for (t*, h): the Laurent series of order M at (t*, h) reproduces (q, q') = (qc, pc) at tc.
    Returns (t*, h, |residual| / (1 + |qc|), iterations)."""
    tol = tol or mp.mpf(10) ** (-(mp.mp.dps - 4))
    ts, h = mp.mpf(ts0), mp.mpf(h0)
    prev = mp.inf
    for it in range(maxit):
        c, dt, dh = laurent(ts, h, M)
        D = tc - ts
        q, p = laurent_eval(c, D)
        qd, pd = laurent_eval(dt, D)        # partial derivatives of the coefficients at fixed D
        qh, ph = laurent_eval(dh, D)
        # d/dt* at fixed tc: D depends on t*, dq/dD = p, dp/dD = q'' = 6 q^2 + tc
        qD, pD = p, 6 * q * q + tc
        J = mp.matrix([[qd - qD, qh], [pd - pD, ph]])
        F = mp.matrix([q - qc, p - pc])
        dx = mp.lu_solve(J, -F)
        ts += dx[0]
        h += dx[1]
        step = max(abs(dx[0]), abs(dx[1]))
        # converged, or stagnated at the rounding level of an ill-conditioned fit (h near a pole: ~ eps D^-6)
        if step < tol * (1 + abs(ts)) or (it > 4 and step > prev / 4 and step < mp.mpf(10) ** (-mp.mp.dps / 3)):
            c, _, _ = laurent(ts, h, M)
            q, p = laurent_eval(c, tc - ts)
            res = max(abs(q - qc), abs(p - pc)) / (1 + abs(qc))
            return ts, h, res, it + 1
        prev = step
    raise RuntimeError("fit_pole: Newton did not converge")


def series_mul(a, b, n):
    """Product of two Laurent series a, b (lists indexed from the offsets oa, ob given as (list, offset))."""
    (la, oa), (lb, ob) = a, b
    out = [mp.mpf(0)] * n
    o = oa + ob
    for i, x in enumerate(la):
        if x == 0:
            continue
        for j, y in enumerate(lb):
            k = i + j
            if k < n:
                out[k] += x * y
    return out, o


def hamiltonian_series(c, ts):
    """The Laurent series of H = q'^2/2 - 2 q^3 - (t* + D) q at the pole: (coefficients, offset); index i is D^(i +
    offset). Only the terms below D^(M - 5) are complete for an order-M series c."""
    M = len(c) - 3
    q = (c, -2)
    p = ([(i - 2) * c[i] for i in range(0, len(c))], -3)    # q' = sum (k) c_k D^(k-1), from D^-3
    n = M + 4
    pp = series_mul(p, p, n)
    q2 = series_mul(q, q, n)
    q3 = series_mul(q2, q, n)
    # bring all to offset -6
    def at(s, k):
        lst, o = s
        i = k - o
        return lst[i] if 0 <= i < len(lst) else mp.mpf(0)
    out = []
    for k in range(-6, M - 5):
        v = at(pp, k) / 2 - 2 * at(q3, k) - ts * at(q, k) - at(q, k - 1)
        out.append(v)
    return out, -6


def series_eval(s, D, skip0=False):
    lst, o = s
    return mp.fsum(x * D ** (i + o) for i, x in enumerate(lst) if not (skip0 and i + o == 0))


def hamiltonian(t, q, p):
    return p * p / 2 - 2 * q ** 3 - t * q


# ------------------------------------------------------------------------------------------------ tritronquee asymptotics

def asym_coeffs(n):
    """b_0..b_n of y ~ -sqrt(x/6) sum_m b_m x^{-5m/2}, x = -t, b_0 = 1:
    2 b_m + sum_{i+j=m, i,j>=1} b_i b_j = -(1/sqrt 6) ((25 (m-1)^2 - 1) / 4) b_{m-1}."""
    b = [mp.mpf(1)]
    r6 = 1 / mp.sqrt(6)
    for m in range(1, n + 1):
        s = mp.fsum(b[i] * b[m - i] for i in range(1, m))
        rhs = -r6 * (25 * (m - 1) ** 2 - 1) / mp.mpf(4) * b[m - 1]
        b.append((rhs - s) / 2)
    return b


def asym_eval(t, b):
    """(y, y', smallest term, terms used) of the optimally truncated series at t (real or complex, principal
    branches of the powers of x = -t)."""
    x = -mp.mpmathify(t)
    w = x ** (-mp.mpf(5) / 2)
    pref = -mp.sqrt(x / 6)
    S = mp.mpf(0)
    dS = mp.mpf(0)                     # d/dx of sum b_m x^{-5m/2}
    best = None
    used = 0
    for m, bm in enumerate(b):
        term = bm * w ** m
        if m > 2 and best is not None and abs(term) > best:
            break
        if m > 0:
            best = abs(term) if best is None else min(best, abs(term))
        S += term
        dS += -mp.mpf(5) * m / 2 * term / x
        used = m
    y = pref * S
    # dy/dx = pref' S + pref S', pref' = pref / (2 x); dy/dt = -dy/dx
    dydx = pref / (2 * x) * S + pref * dS
    return y, -dydx, best, used


# ------------------------------------------------------------------------------------------------ I/O

def s40(x):
    return mp.nstr(x, 40, min_fixed=-mp.inf, max_fixed=mp.inf) if not isinstance(x, mp.mpc) else \
        {"re": s40(x.real), "im": s40(x.imag)}


def f64(x):
    if isinstance(x, mp.mpc):
        return {"re": float(x.real), "im": float(x.imag)}
    return float(x)


def provenance(scripts):
    import numpy
    import scipy
    return {"scripts": scripts, "python": platform.python_version(), "mpmath": mp.__version__,
            "mpmath_backend": mp.libmp.BACKEND, "numpy": numpy.__version__, "scipy": scipy.__version__,
            "mp_dps": mp.mp.dps, "u": U}


def write_json(path, obj):
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path, "w") as f:
        json.dump(obj, f, indent=1)
        f.write("\n")
