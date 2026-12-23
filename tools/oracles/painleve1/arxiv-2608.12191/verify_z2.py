# Origin: ancillary files of arXiv:2608.12191 v2 (https://arxiv.org/abs/2608.12191v2), section numbers as in v2.
# Modified for this repository (this header; MODS below). Distributed under the license of this repository
# (the Battelle BSD-style LICENSE at the repository root), with the permission of the author.
# MODS: none besides this header
import numpy as np
import sympy as sp

# ---------- symbolic identity checks ----------
a, b = sp.symbols('a b')
Delta = 4*a**3 + 27*b**2
alpha2 = a**2/(4*Delta)          # coefficient of A = oint dx/y
beta2  = -sp.Rational(9,8)*b/Delta  # coefficient of B = oint x dx/y

# Claim (paper, eq. det-Z2): with A = 2 dZ0/db, B = 2 dZ0/da,
# Z2 = alpha2*A + beta2*B = (1/24) {log Delta, Z0},  {f,g} = f_a g_b - f_b g_a,
# i.e. the operator D1 = 2*beta2*d_a + 2*alpha2*d_b equals the Hamiltonian
# vector field of (1/24) log Delta:
# {logD, Z0} = logD_a * Z0_b - logD_b * Z0_a
LD = sp.log(Delta)
coeff_da = sp.simplify(-sp.Rational(1,24)*sp.diff(LD, b))   # multiplies Z0_a
coeff_db = sp.simplify(sp.Rational(1,24)*sp.diff(LD, a))    # multiplies Z0_b
print("check d_a coefficient:", sp.simplify(coeff_da - 2*beta2))   # expect 0
print("check d_b coefficient:", sp.simplify(coeff_db - 2*alpha2))  # expect 0
# also D1(Delta) = 0:
print("D1(Delta):", sp.simplify(2*beta2*sp.diff(Delta,a) + 2*alpha2*sp.diff(Delta,b)))

# ---------- numerical contour check ----------
def contour_integrals(av, bv, c1, c2, N=40000, pad=1.6, squeeze=0.35):
    """Integrate around an ellipse enclosing branch points c1,c2 (complex),
    tracking sqrt branch continuously. Returns dict of cycle integrals."""
    ctr = (c1+c2)/2
    L = abs(c2-c1)/2
    phase = (c2-c1)/abs(c2-c1)
    t = np.linspace(0, 2*np.pi, N, endpoint=False)
    # ellipse in rotated frame
    z = ctr + phase*(pad*L*np.cos(t) + 1j*squeeze*L*np.sin(t))
    dz = np.gradient(z, t) * (2*np.pi/N) * N/ (2*np.pi) # dz/dt
    dz = np.gradient(z, t)
    Q = z**3 + av*z + bv
    y = np.sqrt(Q)
    # enforce continuity of branch
    for i in range(1, N):
        if abs(y[i]-y[i-1]) > abs(y[i]+y[i-1]):
            y[i:] = -y[i:]
    Qp  = 3*z**2 + av
    Qpp = 6*z
    s2 = Qpp/(8*Q*y) - 5*Qp**2/(32*Q**2*y)
    f = {
        'Z0': y, 'A': 1/y, 'B': z/y, 'Z2': s2,
    }
    out = {}
    for k, vals in f.items():
        out[k] = np.trapezoid(vals*dz, t)
    return out

def roots(av, bv):
    return np.roots([1, 0, av, bv])

# generic point
av, bv = -1.0, 0.3+0.1j
rt = sorted(roots(av,bv), key=lambda r: r.real)
print("\nbranch points:", rt)
# cycle around the two 'rightmost' roots
res = contour_integrals(av, bv, rt[1], rt[2])
Dl = 4*av**3 + 27*bv**2
Z2_pred = (av**2/(4*Dl))*res['A'] + (-9*bv/(8*Dl))*res['B']
print("Z2 direct :", res['Z2'])
print("Z2 reduced:", Z2_pred)
print("rel err   :", abs(res['Z2']-Z2_pred)/abs(res['Z2']))

# second cycle (leftmost pair) as an independent check
res2 = contour_integrals(av, bv, rt[0], rt[1])
Z2_pred2 = (av**2/(4*Dl))*res2['A'] + (-9*bv/(8*Dl))*res2['B']
print("cycle2 rel err:", abs(res2['Z2']-Z2_pred2)/abs(res2['Z2']))

# ---------- b = 0 landmark values ----------
av, bv = -1.0, 0.0
rt = sorted(roots(av,bv), key=lambda r: r.real)  # -1, 0, 1
res_g2 = contour_integrals(av, bv, 0.0, 1.0)   # gamma_2, cycle over [0,1]
beta_const = float(sp.beta(sp.Rational(3,4), sp.Rational(3,2)))   # paper's beta = B(3/4,3/2)
B14 = float(sp.beta(sp.Rational(1,4), sp.Rational(1,2)))
print("\nb=0, a=-1:")
print("Z0(g2) =", res_g2['Z0'], " expect modulus beta = B(3/4,3/2) =", beta_const)
print("A(g2)  =", res_g2['A'], " expect modulus B(1/4,1/2) =", B14)
print("Z2(g2) =", res_g2['Z2'], " expect A/(16 a) =", res_g2['A']/(16*av))
print("B(1/4,1/2)/16 =", B14/16)
