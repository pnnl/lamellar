# Origin: ancillary files of arXiv:2608.12191 v2 (https://arxiv.org/abs/2608.12191v2), section numbers as in v2.
# Modified for this repository (this header; MODS below). Distributed under the license of this repository
# (the Battelle BSD-style LICENSE at the repository root), with the permission of the author.
# MODS: none besides this header
r"""
stokes_cubic.py -- lateral spectral determinant of the cubic oscillator
========================================================================
Problem:  y''(x) = (x^3 + a x) y(x)   (hbar = 1, b = 0 slice).

Object:   D(a) := W[y_0, y_2], the Wronskian of the Sibuya solutions
subdominant in sector S_0 (positive real axis) and in S_2 (across the
barrier): the resonance-type lateral determinant. Its zeros a_n sit
just below the negative real axis (widths ~ exp(-beta |a_n|^{5/4})),
quantizing the oscillatory cycle; for a >> 0 it decays like
exp(-c_lead a^{5/4}).

Conventions (fix the O(1) constant):
  y_0(x,a) ~ x^{-3/4} exp(-(2/5)x^{5/2} - a x^{1/2}) (Sibuya), realized
  via convergent tail integrals L, M of the subtracted action and the
  s_2+s_4+s_6 Voros corrections; y_k(x,a) := y_0(w^{-k}x, w^{-2k}a),
  w = exp(2 pi i/5), rotation constant 1.
  D(a) := y_0(0,a) y_2'(0,a) - y_0'(0,a) y_2(0,a).

Validated to ~1e-12 against: exact Bessel values at a=0
(y_0(0) = Gamma(1/5) 5^{1/5} / sqrt(5 pi)), Sibuya's constant
W[y_0,y_1] = 2i exp(-i pi/5) for all real a, R- and ray-independence.

Implementation: the ODE solves run in numba-compiled code.  The
integrator is DOP853 with scipy's Butcher tableau and scipy's step-size
control (solve_ivp(method='DOP853') with max_step = inf), so it takes
the same steps as the earlier scipy version of this script.  Batches of
independent solves (grid points, Newton seeds, the five skip
Wronskians) run in parallel threads via numba.prange.

Usage:   python stokes_cubic.py               # full run
         python stokes_cubic.py --quick       # validation only
         python stokes_cubic.py --threads N   # number of threads
                                              # (default: all cores)
Requires: numpy, scipy, sympy, numba
"""
import numpy as np
import sympy as sp
import numba as nb
from numba import prange
from scipy.integrate._ivp import dop853_coefficients as _dc

# ----------------------------------------------------------------------
# symbolic generation of the Voros corrections s_2, s_4, s_6
# for Q = t^3 + A t  (growing-branch convention s_0 = +sqrt(Q))
# ----------------------------------------------------------------------
def _make_g_funcs(kmax=6):
    """Scaling forms: s_k(t, A) = t^{(3-5k)/2} g_k(u), u = A/t^2 (t > 0)."""
    t, A, u = sp.symbols('t A u')
    Q = t**3 + A*t
    s = [sp.sqrt(Q), sp.cancel(-sp.diff(Q, t)/(4*Q))]
    for k in range(2, kmax+1):
        acc = sp.diff(s[k-1], t)
        for j in range(1, k):
            acc += s[j]*s[k-j]
        s.append(sp.simplify(-acc/(2*s[0])))
    funcs = {}
    for k in (2, 4, 6):
        g = sp.simplify(sp.powsimp(s[k].subs(A, u*t**2)
                                   * t**sp.Rational(5*k-3, 2), force=True))
        g = sp.simplify(g.subs(t, 1))     # valid for t > 0, principal branches
        funcs[k] = nb.njit(nogil=True)(sp.lambdify(u, g, 'numpy'))
    return funcs

_GF = _make_g_funcs()
_g2, _g4, _g6 = _GF[2], _GF[4], _GF[6]

# ----------------------------------------------------------------------
# DOP853 (scipy tableau, scipy step control), complex state of size <= 4
# ----------------------------------------------------------------------
_NS = _dc.N_STAGES                                   # 12
_A  = np.ascontiguousarray(_dc.A[:_NS, :_NS])
_B  = np.ascontiguousarray(_dc.B)
_C  = np.ascontiguousarray(_dc.C[:_NS])
_E3 = np.ascontiguousarray(_dc.E3)
_E5 = np.ascontiguousarray(_dc.E5)
_ERR_EXP = -1.0/8.0                                  # -1/(error order + 1)

# right-hand sides, selected by `kind`; parameters in the complex array p
_K_STRIP0 = 0    # b = 0, stripped:   y = (u, u', sigma),     p = (eph, A, Aeff, eph^1.5)
_K_PLAIN  = 1    # plain:             y = (y, y'),            p = (eph, A, B)
_K_STRIPB = 2    # general b, strip:  y = (u, u', sigma, v),  p = (eph, A, B)

@nb.njit(nogil=True, cache=True)
def _rhs(kind, t, y, p, out):
    eph = p[0]
    A = p[1]
    if kind == _K_STRIP0:
        Aeff = p[2]
        sq = p[3]*np.sqrt(t)*np.sqrt(t**2 + Aeff)      # sqrt Q(x(t))
        sigp = -eph*sq                                 # d sigma/dt
        x = eph*t
        sigpp = -eph**2*(3*x**2 + A)/(2*sq)
        out[0] = y[1]
        out[1] = -2*sigp*y[1] - sigpp*y[0]
        out[2] = sigp
    elif kind == _K_PLAIN:
        x = eph*t
        out[0] = y[1]
        out[1] = eph**2*(x**3 + A*x + p[2])*y[0]
    else:
        x = eph*t
        v = y[3]
        vp = eph*(3*x**2 + A)/(2.0*v)                  # dv/dt, branch-continuous
        sigp = -eph*v
        out[0] = y[1]
        out[1] = -2.0*sigp*y[1] + eph*vp*y[0]
        out[2] = sigp
        out[3] = vp

@nb.njit(nogil=True, cache=True)
def _rms(x, scale):
    s = 0.0
    for i in range(x.shape[0]):
        z = x[i]/scale[i]
        s += z.real*z.real + z.imag*z.imag
    return np.sqrt(s/x.shape[0])

@nb.njit(nogil=True, cache=True)
def _dop853(kind, p, t0, y0, t1, rtol, atol):
    """Integrate from t0 to t1; returns (y(t1), ok)."""
    n = y0.shape[0]
    direction = 1.0 if t1 > t0 else -1.0
    y = y0.copy()
    f = np.empty(n, np.complex128)
    _rhs(kind, t0, y, p, f)
    # ---- initial step (scipy select_initial_step, order 7) ------------
    interval = abs(t1 - t0)
    scale = np.empty(n)
    for i in range(n):
        scale[i] = atol + abs(y[i])*rtol
    d0 = _rms(y, scale)
    d1 = _rms(f, scale)
    if d0 < 1e-5 or d1 < 1e-5:
        h0 = 1e-6
    else:
        h0 = 0.01*d0/d1
    h0 = min(h0, interval)
    y1 = y + h0*direction*f
    f1 = np.empty(n, np.complex128)
    _rhs(kind, t0 + h0*direction, y1, p, f1)
    d2 = _rms(f1 - f, scale)/h0
    if d1 <= 1e-15 and d2 <= 1e-15:
        h1 = max(1e-6, h0*1e-3)
    else:
        h1 = (0.01/max(d1, d2))**(1.0/8.0)
    h_abs = min(100*h0, h1, interval)
    # ---- main loop (scipy RungeKutta._step_impl) ----------------------
    K = np.empty((_NS + 1, n), np.complex128)
    ys = np.empty(n, np.complex128)
    ynew = np.empty(n, np.complex128)
    fnew = np.empty(n, np.complex128)
    err5 = np.empty(n, np.complex128)
    err3 = np.empty(n, np.complex128)
    t = t0
    while direction*(t - t1) < 0:
        min_step = 10*abs(np.nextafter(t, direction*np.inf) - t)
        if h_abs < min_step:
            h_abs = min_step
        accepted = False
        rejected = False
        while not accepted:
            if h_abs < min_step:
                return y, False
            h = h_abs*direction
            t_new = t + h
            if direction*(t_new - t1) > 0:
                t_new = t1
            h = t_new - t
            h_abs = abs(h)
            # Runge-Kutta stages
            for i in range(n):
                K[0, i] = f[i]
            for s in range(1, _NS):
                for i in range(n):
                    acc = 0j
                    for j in range(s):
                        acc += K[j, i]*_A[s, j]
                    ys[i] = y[i] + acc*h
                _rhs(kind, t + _C[s]*h, ys, p, K[s])
            for i in range(n):
                acc = 0j
                for j in range(_NS):
                    acc += K[j, i]*_B[j]
                ynew[i] = y[i] + h*acc
            _rhs(kind, t + h, ynew, p, fnew)
            for i in range(n):
                K[_NS, i] = fnew[i]
            # error estimate (scipy DOP853._estimate_error_norm)
            e5 = 0.0
            e3 = 0.0
            for i in range(n):
                sc = atol + max(abs(y[i]), abs(ynew[i]))*rtol
                a5 = 0j
                a3 = 0j
                for j in range(_NS + 1):
                    a5 += K[j, i]*_E5[j]
                    a3 += K[j, i]*_E3[j]
                err5[i] = a5/sc
                err3[i] = a3/sc
                e5 += err5[i].real**2 + err5[i].imag**2
                e3 += err3[i].real**2 + err3[i].imag**2
            if e5 == 0.0 and e3 == 0.0:
                en = 0.0
            else:
                en = abs(h)*e5/np.sqrt((e5 + 0.01*e3)*n)
            if en < 1.0:
                if en == 0.0:
                    factor = 10.0
                else:
                    factor = min(10.0, 0.9*en**_ERR_EXP)
                if rejected:
                    factor = min(1.0, factor)
                h_abs *= factor
                accepted = True
            else:
                h_abs *= max(0.2, 0.9*en**_ERR_EXP)
                rejected = True
        t = t_new
        for i in range(n):
            y[i] = ynew[i]
            f[i] = fnew[i]
    return y, True

# ----------------------------------------------------------------------
# tail quadrature on [R, infinity) via t = R/w^2, w in (0,1]
# ----------------------------------------------------------------------
_GLN = 400
_gl_x, _gl_w = np.polynomial.legendre.leggauss(_GLN)
_gl_x = 0.5*(_gl_x + 1.0)      # map to (0,1)
_gl_w = 0.5*_gl_w

@nb.njit(nogil=True, cache=True)
def _sk(k, eph, tt, Aeff):
    """s_k along the ray x = e^{i phi} t, cancellation-free scaling form."""
    uu = Aeff/tt**2
    if k == 2:
        g = _g2(uu)
    elif k == 4:
        g = _g4(uu)
    else:
        g = _g6(uu)
    return (eph*tt)**((3.0 - 5.0*k)/2.0)*g

@nb.njit(nogil=True, cache=True)
def _LM_tail_ray(R, Aeff, eph):
    """L: subtracted action  sqrt(Q) - x^{3/2} - (A/2) x^{-1/2};
    M: s_2 + s_4 + s_6; both integrated over x = e^{i phi} t, t >= R."""
    L = 0j
    M = 0j
    for i in range(_GLN):
        w = _gl_x[i]
        tt = R/w**2
        jac = 2.0*R/w**3
        uu = Aeff/tt**2
        fL = -(eph*tt)**1.5*uu**2/(2.0*(np.sqrt(1.0 + uu) + 1.0)**2)
        fM = _sk(2, eph, tt, Aeff) + _sk(4, eph, tt, Aeff) + _sk(6, eph, tt, Aeff)
        L += _gl_w[i]*fL*jac
        M += _gl_w[i]*fM*jac
    return eph*L, eph*M

# ----------------------------------------------------------------------
# Sibuya solution at the origin, b = 0, with s_2 + s_4 + s_6 corrections
# ----------------------------------------------------------------------
@nb.njit(nogil=True, cache=True)
def _sibuya0(A, R, rtol, atol, phi):
    """Core of sibuya_at_origin; R <= 0 selects the default radius.
    Returns (Y0, Y0p, chi, ok)."""
    if R <= 0.0:
        R = 22.0 + 1.6*np.sqrt(abs(A))
    if phi == 0.0 and abs(A) > 0 and abs(np.angle(A) - np.pi) < 0.15:
        phi = np.pi/12.0          # auto-dodge an on-axis turning point
    eph = np.exp(1j*phi)
    Aeff = A*eph**(-2)            # u = Aeff / t^2 along the ray
    eph15 = eph**1.5
    # ---- seed at t = R (x_R = e^{i phi} R) ------------------------------
    s2R = _sk(2, eph, R, Aeff)
    s4R = _sk(4, eph, R, Aeff)
    s6R = _sk(6, eph, R, Aeff)
    sqR = eph15*np.sqrt(R)*np.sqrt(R**2 + Aeff)
    Podd = sqR + s2R + s4R + s6R              # growing-branch odd part
    xR = eph*R
    E = 0.4*xR**2.5 + A*np.sqrt(xR)
    Lr, Mr = _LM_tail_ray(R, Aeff, eph)
    chi0 = -E + Lr + Mr                       # log of Sibuya normalisation
    u0 = Podd**(-0.5)                         # exact even part prefactor
    h = 1e-6*R
    tp = R + h
    tm = R - h
    Pp = (eph15*np.sqrt(tp)*np.sqrt(tp**2 + Aeff) + _sk(2, eph, tp, Aeff)
          + _sk(4, eph, tp, Aeff) + _sk(6, eph, tp, Aeff))
    Pm = (eph15*np.sqrt(tm)*np.sqrt(tm**2 + Aeff) + _sk(2, eph, tm, Aeff)
          + _sk(4, eph, tm, Aeff) + _sk(6, eph, tm, Aeff))
    dPodd = (Pp - Pm)/(2*h*eph)
    Peven = -0.5*dPodd/Podd                   # d/dx, not d/dt
    up0 = u0*eph*(-(s2R + s4R + s6R) + Peven) # du/dt = e^{i phi} du/dx
    # ---- stage 1: stripped integration R -> delta ----------------------
    delta = min(1.0, 6.0/np.sqrt(1.0 + abs(A)))
    p = np.array([eph, A, Aeff, eph15])
    y1, ok1 = _dop853(_K_STRIP0, p, R, np.array([u0, up0, 0j]), delta, rtol, atol)
    u_d = y1[0]
    up_d = y1[1]
    sig_d = y1[2]
    # ---- unstrip and stage 2: plain integration delta -> 0 -------------
    sqd = eph15*np.sqrt(delta)*np.sqrt(delta**2 + Aeff)
    Y_d = u_d
    Yp_d = up_d + (-eph*sqd)*u_d
    p2 = np.array([eph, A, 0j, 0j])
    y2, ok2 = _dop853(_K_PLAIN, p2, delta, np.array([Y_d, Yp_d]), 0.0, rtol, atol)
    ok = ok1 and ok2
    if not ok:
        nan = complex(np.nan, np.nan)
        return nan, nan, nan, False
    return y2[0], y2[1]/eph, chi0 + sig_d, True

def sibuya_at_origin(A, R=None, rtol=1e-12, atol=1e-13, phi=0.0):
    """
    Return (Y0, Y0p, chi): y_0(0, A) = Y0 * exp(chi),
                           y_0'(0, A) = Y0p * exp(chi),
    with Y0, Y0p order-one and chi the accumulated complex exponent.
    Integration proceeds along the ray x = e^{i phi} t inside S_0
    (|phi| < pi/5); the result is phi-independent.  Use phi != 0 when
    A is (near) negative real, so the turning point leaves the path.
    """
    Y0, Y0p, chi, _ = _sibuya0(complex(A), -1.0 if R is None else float(R),
                               rtol, atol, float(phi))
    return Y0, Y0p, chi

# ----------------------------------------------------------------------
# the lateral determinant D(a) = W[y_0, y_2]
# ----------------------------------------------------------------------
_W = np.exp(2j*np.pi/5)

@nb.njit(nogil=True, cache=True)
def _lateral_D(a):
    Ya, Yap, ca, _ = _sibuya0(a, -1.0, 1e-12, 1e-13, 0.0)
    Yb, Ybp, cb, _ = _sibuya0(a*_W**(-4), -1.0, 1e-12, 1e-13, 0.0)
    t1 = Ya*(Ybp*_W**(-2))
    t2 = Yap*Yb
    What = t1 - t2
    health = abs(What)/(abs(t1) + abs(t2))
    logabsD = np.log(abs(What)) + (ca + cb).real
    return logabsD, What, health

def lateral_D(a):
    """Return (logabsD, What, health):
    log|D(a)|; the rescaled Wronskian What (zeros = zeros of D); and
    health = |What| / (sum of product magnitudes): catastrophic-
    cancellation monitor (results unreliable when health < ~1e-9)."""
    return _lateral_D(complex(a))

@nb.njit(parallel=True, cache=True)
def lateral_D_batch(avals):
    """lateral_D over an array of points, in parallel threads."""
    n = avals.shape[0]
    ld = np.empty(n)
    wh = np.empty(n, np.complex128)
    hl = np.empty(n)
    for i in prange(n):
        ld[i], wh[i], hl[i] = _lateral_D(avals[i])
    return ld, wh, hl

@nb.njit(nogil=True, cache=True)
def _newton_D(a):
    """Newton iteration on What(a) (zeros of D), as in eigenvalues()."""
    for _ in range(12):
        h = 1e-6*(1 + abs(a))
        F0 = _lateral_D(a)[1]
        Fp = (_lateral_D(a + h)[1] - _lateral_D(a - h)[1])/(2*h)
        da = F0/Fp
        a -= da
        if abs(da) < 1e-11*(1 + abs(a)):
            break
    return a

@nb.njit(parallel=True, cache=True)
def newton_D_batch(starts):
    out = np.empty(starts.shape[0], np.complex128)
    for i in prange(starts.shape[0]):
        out[i] = _newton_D(starts[i])
    return out

# ----------------------------------------------------------------------
# driver
# ----------------------------------------------------------------------
BETA = 0.9585121877884739          # B(3/4, 3/2)
B14  = 5.244115108584238           # B(1/4, 1/2)

def validate():
    import math
    ok = True
    y0e  = math.gamma(0.2)*5**0.2/math.sqrt(5*math.pi)
    y0pe = math.gamma(-0.2)/(5**0.2*math.sqrt(5*math.pi))
    Y0, Y0p, chi = sibuya_at_origin(0j)
    e1 = abs(Y0*np.exp(chi)-y0e) + abs(Y0p*np.exp(chi)-y0pe)
    print(f"[validate] Bessel a=0:          {e1:.2e}"); ok &= e1 < 1e-9
    errs = []
    for a in (2.0, -5.0, -11.0):
        Y0, Y0p, c0 = sibuya_at_origin(a+0j)
        Y1, Y1p, c1 = sibuya_at_origin(a*_W**(-2))
        Wr = (Y0*np.exp(c0))*(Y1p/_W*np.exp(c1)) - (Y0p*np.exp(c0))*(Y1*np.exp(c1))
        errs.append(abs(Wr - 2j*np.exp(-1j*np.pi/5)))
    e2 = max(errs)
    print(f"[validate] Sibuya W[y0,y1]:     {e2:.2e}"); ok &= e2 < 1e-8
    la, lb = (np.log(sibuya_at_origin(6*np.exp(2.2j), R=r)[0]) +
              sibuya_at_origin(6*np.exp(2.2j), R=r)[2] for r in (20.0, 34.0))
    e3 = abs(la-lb)
    print(f"[validate] R-independence:      {e3:.2e}"); ok &= e3 < 1e-9
    print("[validate]", "ALL PASS" if ok else "*** FAILURE ***")
    return ok

def eigenvalues():
    print("\n=== zeros of D(a) = W[y0,y2] (resonances), hbar = 1 ===")
    starts = [-2.5166-0.02j, -6.2073, -9.3578, -12.2545, -14.9865, -17.5980]
    print(f"{'n':>2} {'Re a_n':>14} {'Im a_n':>12} {'BS+h^2':>11}")
    from scipy.optimize import brentq
    zeros = newton_D_batch(np.array(starts, dtype=np.complex128))
    for n, a in enumerate(zeros):
        f = lambda L: BETA*L**1.25 + (B14/16.0)*L**-1.25 - 2*np.pi*(n+0.5)
        Lp = brentq(f, 0.2, 400.0)
        print(f"{n:>2} {a.real:>14.9f} {a.imag:>+12.3e} {-Lp:>11.5f}")

def growth(amin=12.0, amax=100.0, npts=24):
    print("\n=== growth side: log|D(a)|, a > 0 ===")
    print(f"{'a':>9} {'log|D|':>16} {'health':>9}")
    agrid = np.geomspace(amin, amax, npts)
    lds, _, hls = lateral_D_batch(agrid.astype(np.complex128))
    rows = list(zip(agrid, lds, hls))
    for a, ld, hl in rows:
        print(f"{a:9.4f} {ld:16.8f} {hl:9.1e}")
    good = [(a, ld) for a, ld, hl in rows if hl > 1e-9]
    if len(good) < len(rows):
        print(f"[warn] dropped {len(rows)-len(good)} low-health points")
    aa = np.array([g[0] for g in good]); rr = np.array([g[1] for g in good])
    X = np.column_stack([aa**1.25, np.ones_like(aa), aa**-1.25, np.log(aa)])
    c, *_ = np.linalg.lstsq(X, rr, rcond=None)
    print(f"\nfree fit:  c_lead = {c[0]:+.7f}   c_log = {c[3]:+.2e}")
    print(f"candidates: -beta/2sqrt2 = {-BETA/2**1.5:+.6f}   "
          f"-beta/sqrt2 = {-BETA/2**0.5:+.6f}")
    lead = min((-BETA/2**1.5, -BETA/2**0.5), key=lambda v: abs(v-c[0]))
    r2 = rr - lead*aa**1.25
    X2 = np.column_stack([np.ones_like(aa), aa**-1.25, aa**-3.75])
    c2, *_ = np.linalg.lstsq(X2, r2, rcond=None)
    res = r2 - X2@c2
    print(f"\nfixed lead = {lead:+.6f}:")
    print(f"  c0 (matching constant) = {c2[0]:+.8f}")
    print(f"  c1 [vs 0.115880 (one cycle) / 0.231759 (pair)] = {c2[1]:+.7f}")
    print(f"  c2 (a^-15/4)           = {c2[2]:+.5f}")
    print(f"  rms residual           = {np.sqrt(np.mean(res**2)):.2e}")
    print("\n--- CSV (a, logD, health) for reporting back ---")
    for a, ld, hl in rows:
        print(f"{a:.6f},{ld:.10f},{hl:.3e}")


# ----------------------------------------------------------------------
# general slice: Q = x^3 + A x + B  (for the divisor comparison)
# ----------------------------------------------------------------------
@nb.njit(nogil=True, cache=True)
def _sibuya_ab(A, B, R, rtol, atol, phi):
    """Core of sibuya_at_origin_ab; R <= 0 selects the default radius.
    Returns (Y0, Y0p, chi, ok)."""
    if R <= 0.0:
        R = 24.0 + 1.6*np.sqrt(abs(A)) + 1.2*abs(B)**(1.0/3.0)
    if phi == 0.0:
        # dodge any turning point sitting near the integration ray
        rts = np.roots(np.array([1.0 + 0j, 0j, A, B]))
        for phic in (0.0, np.pi/12.0, -np.pi/12.0, np.pi/7.0):
            good = True
            for r in rts:
                if abs(r) > 1e-12:
                    if not (abs(((np.angle(r) - phic + np.pi) % (2*np.pi)) - np.pi) > 0.10
                            or abs(r) > 1.2*R):
                        good = False
            if good:
                phi = phic
                break
    eph = np.exp(1j*phi)
    xR = eph*R
    # branch-continuous sqrt(Q) carried as an ODE variable, seeded principal
    QR = xR**3 + A*xR + B
    vR = np.sqrt(QR)
    if vR.real < 0:
        vR = -vR                      # decaying branch: Re sqrt(Q) > 0 at R
    # seed normalisation: E + L tail (stable grouping)
    E = 0.4*xR**2.5 + A*np.sqrt(xR)
    L = 0j
    for i in range(_GLN):
        w = _gl_x[i]
        tt = R/w**2
        jac = 2.0*R/w**3
        x = eph*tt
        u = (A*x + B)/x**3
        fL = (-(x**1.5)*u**2/(2.0*(np.sqrt(1.0 + u) + 1.0)**2)
              + B/(2.0*x**1.5))
        L += _gl_w[i]*fL*jac
    Lr = eph*L
    chi0 = -E + Lr
    u0 = vR**(-0.5)
    up0 = u0*eph*(-(3*xR**2 + A)/(4.0*QR))     # even part, leading order
    delta = min(1.0, 6.0/np.sqrt(1.0 + abs(A) + abs(B)**(2.0/3.0)))
    p = np.array([eph, A, B])
    y1, ok1 = _dop853(_K_STRIPB, p, R, np.array([u0, up0, 0j, vR]), delta,
                      rtol, atol)
    u_d = y1[0]
    up_d = y1[1]
    sig_d = y1[2]
    v_d = y1[3]
    Y_d = u_d
    Yp_d = up_d + (-eph*v_d)*u_d
    y2, ok2 = _dop853(_K_PLAIN, p, delta, np.array([Y_d, Yp_d]), 0.0, rtol, atol)
    if not (ok1 and ok2):
        nan = complex(np.nan, np.nan)
        return nan, nan, nan, False
    return y2[0], y2[1]/eph, chi0 + sig_d, True

def sibuya_at_origin_ab(A, B, R=None, rtol=1e-11, atol=1e-12, phi=0.0):
    """Sibuya solution at the origin for Q = x^3 + A x + B, integrated
    along the ray x = e^{i phi} t.  Normalisation: leading Sibuya
    (E-term + subtracted-action tail; no s_k corrections), sufficient
    for zero-detection of Wronskians.  Returns (Y0, Y0p, chi)."""
    Y0, Y0p, chi, _ = _sibuya_ab(complex(A), complex(B),
                                 -1.0 if R is None else float(R),
                                 rtol, atol, float(phi))
    return Y0, Y0p, chi

@nb.njit(nogil=True, cache=True)
def _sibuya_ab_retry(A, B):
    """As skip_multiplier_ratios: try phi = 0 (auto-dodge), then +-pi/12."""
    nan = complex(np.nan, np.nan)
    for phi in (0.0, np.pi/12.0, -np.pi/12.0):
        Y0, Y0p, chi, ok = _sibuya_ab(A, B, -1.0, 1e-11, 1e-12, phi)
        if ok:
            return Y0, Y0p, chi, True
    return nan, nan, nan, False

@nb.njit(parallel=True, cache=True)
def skip_ratios_batch(avals, bvals):
    """For each (a, b), the five cancellation ratios
    r_k = |W[y_k, y_{k+2}]| / (|t1| + |t2|), k = 0..4 (mod 5).
    All 5 n Sibuya solves run in parallel threads.  Returns (n, 5);
    rows whose solves failed are NaN."""
    n = avals.shape[0]
    Y = np.empty((n, 5), np.complex128)
    Yp = np.empty((n, 5), np.complex128)
    for idx in prange(5*n):
        i = idx//5
        k = idx % 5
        Ak = avals[i]*_W**(-2*k)
        Bk = bvals[i]*_W**(-3*k)
        Y0, Y0p, _, ok = _sibuya_ab_retry(Ak, Bk)
        Y[i, k] = Y0
        Yp[i, k] = Y0p
    out = np.empty((n, 5))
    for i in range(n):
        for k in range(5):
            k2 = (k + 2) % 5
            t1 = Y[i, k]*(Yp[i, k2]*_W**(-k2))
            t2 = (Yp[i, k]*_W**(-k))*Y[i, k2]
            out[i, k] = abs(t1 - t2)/(abs(t1) + abs(t2))
    return out

def skip_multiplier_ratios(a, b):
    """For Q0 = x^3 + a x + b return the five cancellation ratios
    r_k = |W[y_k, y_{k+2}]| / (|t1| + |t2|),  k = 0..4  (mod 5).
    r_k -> 0 exactly on the zero divisor of the k-th skip-Wronskian;
    generic points have r_k = O(1).  Normalisation-free."""
    r = skip_ratios_batch(np.array([complex(a)]), np.array([complex(b)]))[0]
    if np.isnan(r).any():
        raise RuntimeError("solver failed")
    return list(r)

# ----------------------------------------------------------------------
# complex log D(a, 0) on the general-slice solver (for wall_map_multicore)
# ----------------------------------------------------------------------
@nb.njit(nogil=True, cache=True)
def _dlog_ab(a):
    Ya, Yap, ca, _ = _sibuya_ab(a, 0j, -1.0, 1e-11, 1e-12, 0.0)
    Yb, Ybp, cb, _ = _sibuya_ab(a*_W**(-4), 0j, -1.0, 1e-11, 1e-12, 0.0)
    t1 = Ya*(Ybp*_W**(-2))
    t2 = Yap*Yb
    Wh = t1 - t2
    return np.log(Wh) + ca + cb, abs(Wh)/(abs(t1) + abs(t2))

def dlog_ab(a):
    """(log D(a, 0), cancellation ratio) at one point."""
    return _dlog_ab(complex(a))

@nb.njit(parallel=True, cache=True)
def dlog_batch(avals):
    """log D(a, 0) and the cancellation ratio over an array, threaded."""
    n = avals.shape[0]
    lg = np.empty(n, np.complex128)
    ratio = np.empty(n)
    for i in prange(n):
        lg[i], ratio[i] = _dlog_ab(avals[i])
    return lg, ratio

@nb.njit(nogil=True, cache=True)
def _polish(a):
    """Newton on D through its log-derivative: a <- a - 1/(log D)'."""
    da = 1.0 + 0j
    for _ in range(18):
        hh = 3e-7*(1 + abs(a))
        Fp = (_dlog_ab(a + hh)[0] - _dlog_ab(a - hh)[0])/(2*hh)
        da = 1.0/Fp
        a = a - da
        if abs(da) < 1e-9*(1 + abs(a)):
            break
    return a, abs(da)

@nb.njit(parallel=True, cache=True)
def polish_batch(seeds):
    """Polish an array of seeds in parallel threads; returns (zeros, |last step|)."""
    n = seeds.shape[0]
    out = np.empty(n, np.complex128)
    err = np.empty(n)
    for i in prange(n):
        out[i], err[i] = _polish(seeds[i])
    return out, err

def set_threads_from_argv(argv):
    """Honour --threads N (default: numba's default, all cores)."""
    if "--threads" in argv:
        nb.set_num_threads(int(argv[argv.index("--threads") + 1]))


if __name__ == "__main__":
    import sys
    set_threads_from_argv(sys.argv)
    validate()
    if "--quick" not in sys.argv:
        eigenvalues()
        growth()
