# Origin: ancillary files of arXiv:2608.12191 v2 (https://arxiv.org/abs/2608.12191v2), section numbers as in v2.
# Modified for this repository (this header; MODS below). Distributed under the license of this repository
# (the Battelle BSD-style LICENSE at the repository root), with the permission of the author.
# MODS: none besides this header
"""
Reduce the second WKB form  s2 dx = [Q''/(8Q^{3/2}) - 5 Q'^2/(32 Q^{5/2})] dx
on the elliptic curve y^2 = Q(x) = x^3 + a x + b
to the second-kind basis  omega = dx/y,  eta = x dx/y   (mod exact forms).

Representation: a form  R(x) dx / y^(2m+1)  with R a polynomial in x over Q(a,b).
Reduction rule (Griffiths-Dwork): write R = u*Q + v*Q' (gcd(Q,Q')=1 for Delta != 0);
then, using d(v * y^{1-2m}) = v' y^{1-2m} dx - ((2m-1)/2) v Q' y^{-(2m+1)} dx,
    R dx/y^{2m+1}  ==  [u + 2 v'/(2m-1)] dx / y^{2m-1}   (mod exact).
Iterate until m = 0, i.e. denominator y^1; final numerator has degree <= 1:
    (alpha + beta x) dx / y.
"""
import sympy as sp

x, a, b = sp.symbols('x a b')
Q  = x**3 + a*x + b
Qp = sp.diff(Q, x)
Delta = 4*a**3 + 27*b**2

def decompose(R):
    """R = u*Q + v*Q' with u,v polys in x over Q(a,b). Uses extended gcd."""
    R = sp.Poly(R, x, domain=sp.QQ.frac_field(a, b))
    P1 = sp.Poly(Q, x, domain=sp.QQ.frac_field(a, b))
    P2 = sp.Poly(Qp, x, domain=sp.QQ.frac_field(a, b))
    s, t, g = P1.gcdex(P2)   # s*Q + t*Q' = g (a unit in x)
    ginv = 1/g.as_expr()
    u0 = sp.expand(R.as_expr()*s.as_expr()*ginv)
    v0 = sp.expand(R.as_expr()*t.as_expr()*ginv)
    # reduce deg of v0: v0 = q*Q + r  => v0*Q' = r*Q' + q*Q'*Q, fold q*Q' into u
    qq, rr = sp.div(sp.Poly(v0, x, domain=sp.QQ.frac_field(a,b)),
                    sp.Poly(Q,  x, domain=sp.QQ.frac_field(a,b)))
    v = rr.as_expr()
    u = sp.expand(u0 + qq.as_expr()*Qp)
    # check
    chk = sp.simplify(sp.expand(u*Q + v*Qp - R.as_expr()))
    assert chk == 0, chk
    return sp.simplify(u), sp.simplify(v)

def reduce_once(R, m):
    """R dx/y^{2m+1} -> R2 dx/y^{2m-1}  (mod exact), m >= 1."""
    u, v = decompose(R)
    R2 = sp.simplify(u + sp.Rational(2, 2*m-1)*sp.diff(v, x))
    return R2

def reduce_to_basis(terms):
    """terms: list of (R, m) meaning sum R dx/y^{2m+1}. Returns (alpha, beta):
       total == alpha*dx/y + beta*x dx/y mod exact."""
    # collect by m
    from collections import defaultdict
    d = defaultdict(lambda: sp.Integer(0))
    for R, m in terms:
        d[m] += R
    mmax = max(d)
    while mmax > 0:
        R2 = reduce_once(sp.expand(d[mmax]), mmax)
        d[mmax-1] = sp.expand(d[mmax-1] + R2)
        del d[mmax]
        mmax = max(d)
    R0 = sp.Poly(sp.expand(d[0]), x, domain=sp.QQ.frac_field(a,b))
    assert R0.degree() <= 1, R0
    beta  = sp.simplify(R0.coeff_monomial(x))
    alpha = sp.simplify(R0.coeff_monomial(1))
    return alpha, beta

# s2 dx = Q''/(8) * dx/y^3  - 5 Q'^2/32 * dx/y^5
Qpp = sp.diff(Q, x, 2)
alpha2, beta2 = reduce_to_basis([(Qpp/8, 1), (sp.Rational(-5,32)*Qp**2, 2)])
alpha2 = sp.simplify(sp.factor(alpha2))
beta2  = sp.simplify(sp.factor(beta2))
print("Z2(gamma) = alpha2 * A(gamma) + beta2 * B(gamma),  A=oint dx/y, B=oint x dx/y")
print("alpha2 =", alpha2)
print("beta2  =", beta2)
print("alpha2 * Delta =", sp.factor(sp.expand(alpha2*Delta)))
print("beta2  * Delta =", sp.factor(sp.expand(beta2*Delta)))

# weight check: wt(alpha2) should be -2 (weights a:2 b:3), wt(beta2) = -3

# ======================================================================
# Z4 mode: reduce s4 dx, specialize to b = 0, and check the measured
# a^{-15/4} coefficient c2 of log D(a)  (run: python3 gd_reduce.py --z4)
# ======================================================================
def z4_check(c2_measured=0.535757):
    import numpy as np
    # measured value: 4-parameter refit of the a in [12,100] growth data
    # (exact geomspace grid) including the a^{-25/4} truncation term;
    # rms 4.5e-10, c0 = log 2 to 9 digits, c1 to 8.6e-7.
    import math
    y2 = Q
    # Riccati/Voros recursion for s_k with s0 = sqrt(Q)
    sq = sp.sqrt(Q)
    s = [sq, sp.cancel(-Qp/(4*Q))]
    for k in range(2, 5):
        acc = sp.diff(s[k-1], x)
        for j in range(1, k):
            acc += s[j]*s[k-j]
        s.append(sp.simplify(-acc/(2*s[0])))
    # bring s4 to a single polynomial over y^{2m+1}
    for m in range(3, 8):
        cand = sp.simplify(sp.expand(sp.powsimp(s[4]*Q**sp.Rational(2*m+1, 2),
                                                force=True)))
        if cand.is_polynomial(x):
            poly4, m4 = sp.expand(cand), m
            break
    else:
        raise RuntimeError("could not polynomialize s4")
    # sanity: same pathway must reproduce (alpha2, beta2) for s2
    cand2 = sp.simplify(sp.expand(sp.powsimp(s[2]*Q**sp.Rational(5, 2),
                                             force=True)))
    a2c, b2c = reduce_to_basis([(sp.expand(cand2), 2)])
    assert sp.simplify(a2c - alpha2) == 0 and sp.simplify(b2c - beta2) == 0
    print("[z4] s2 pathway cross-check OK")
    alpha4, beta4 = reduce_to_basis([(poly4, m4)])
    alpha4 = sp.factor(sp.simplify(alpha4))
    beta4  = sp.factor(sp.simplify(beta4))
    print("alpha4 * Delta^2 =", sp.factor(sp.expand(alpha4*Delta**2)))
    print("beta4  * Delta^2 =", sp.factor(sp.expand(beta4*Delta**2)))
    # b = 0 specialization
    a40 = sp.simplify(alpha4.subs(b, 0))
    b40 = sp.simplify(beta4.subs(b, 0))
    print("b=0:  alpha4 =", a40, "   beta4 =", b40)
    # cycle periods on y^2 = x(x^2+a), cycle around [0, i sqrt(a)], a > 0:
    #   A+ = e^{i pi/4} B(1/4,1/2) a^{-1/4},  B+ = e^{3i pi/4} B(3/4,1/2) a^{1/4}
    B14 = math.gamma(0.25)*math.gamma(0.5)/math.gamma(0.75)
    B34 = math.gamma(0.75)*math.gamma(0.5)/math.gamma(1.25)
    B3432 = math.gamma(0.75)*math.gamma(1.5)/math.gamma(2.25)
    aa = 1.0     # evaluate coefficients at a = 1 (pure scaling)
    Ap = np.exp(1j*np.pi/4)*B14
    Bp = np.exp(3j*np.pi/4)*B34
    # calibration: Z0+ = e^{3i pi/4} B(3/4,3/2), Z2+ = e^{i pi/4} B14/16
    Z2p = complex(sp.simplify(alpha2.subs([(a,1),(b,0)])))*Ap \
        + complex(sp.simplify(beta2.subs([(a,1),(b,0)])))*Bp
    assert abs(Z2p - np.exp(1j*np.pi/4)*B14/16) < 1e-12, Z2p
    print("[z4] orientation calibration against verified Z2 OK")
    Z4p = complex(a40.subs(a, 1))*Ap + complex(b40.subs(a, 1))*Bp
    c2_pred = Z4p.real
    print(f"\nZ4(gamma+) at a=1:  {Z4p:.10f}")
    print(f"c2 predicted  = Re Z4(gamma+) = {c2_pred:+.7f}")
    print(f"c2 measured   (growth fit)    = {c2_measured:+.7f}")
    print(f"relative difference           = {abs(c2_pred-c2_measured)/abs(c2_pred):.2e}")

if __name__ == "__main__":
    import sys
    import numpy as np
    if "--z4" in sys.argv:
        z4_check()
