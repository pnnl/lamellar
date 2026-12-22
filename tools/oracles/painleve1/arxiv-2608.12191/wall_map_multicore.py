# Origin: ancillary files of arXiv:2608.12191 v2 (https://arxiv.org/abs/2608.12191v2), section numbers as in v2.
# Modified for this repository (this header; MODS below). Distributed under the license of this repository
# (the Battelle BSD-style LICENSE at the repository root), with the permission of the author.
# MODS: this header; stokes_cubic.py is found beside this file under `python -I` (see MOD below).
r"""
wall_map_multicore.py -- zero walls of the lateral determinant D(a, 0)
=============================================================
The b = 0 shadow of the Quillen-transfer statement: by weight
quasi-homogeneity, the semiclassical concentration of the curvature
current 2 pi i [div D] on anti-Stokes walls is equivalent, at
hbar = 1, to radial equidistribution of the zeros of the entire
function a -> D(a, 0) = W[y_0, y_2](a) in the complex a-plane
(Levin completely-regular-growth density law):

    zeros concentrate on rays where the indicator
    h(theta) = lim R^{-5/4} log|D(R e^{i theta})|
    has corners, with counting  N_ray(R) = (R^{5/4}/(2 pi rho)) *
    [h'(theta+) - h'(theta-)],  rho = 5/4.

This script measures, independently:
  (1) sector zero counts on the annulus R1 < |a| < R2 by the
      argument principle (boundary phase winding);
  (2) the indicator h(theta) at the two radii, with a collapse test
      (CRG evidence) and finite-difference corner jumps;
  (3) polished zero positions per wall (complex Newton), giving the
      empirical spacing density Delta-c per wall,
and prints the comparison  counted density  vs  spacing density  vs
Levin jump prediction, with the resonance ray theta = pi as control
(predicted coefficient beta = B(3/4,3/2), i.e. 3 zeros in the
default annulus, at |a| ~ 15.0, 17.6, 20.1).

Parallelism: all evaluations of D run in numba-compiled code on
parallel threads (stokes_cubic.dlog_batch, polish_batch).
--threads N sets the number of threads (default: all cores);
--procs N is accepted as an alias.  --fast runs the larger annulus
10 < |a| < 30 on a 480 x 48 grid.
Note: polished zero imaginary parts are resolved only to ~1e-6
(finite-difference floor); resonance widths below that print as
numerical zero.
Requires: numpy, scipy, sympy, numba, and stokes_cubic.py in the
same directory.
"""
import sys
import numpy as np
import os as _os
import sys as _sys
# MOD: find stokes_cubic.py beside this file also under `python -I` (no script directory on sys.path)
_sys.path.insert(0, _os.path.dirname(_os.path.abspath(__file__)))
import stokes_cubic as sc  # noqa: E402

W5   = np.exp(2j*np.pi/5)
BETA = 0.9585121877884739
RHO  = 1.25

# ------------------------------------------------------------------
# complex log D(a, 0) via the two Sibuya factors (root-dodging path):
# stokes_cubic.dlog_ab (one point), dlog_batch (array, threaded)
# ------------------------------------------------------------------
def dlog(a):
    return sc.dlog_ab(complex(a))

def unwrap(ph):
    ph = np.array(ph, float).copy()
    bad = 0
    for i in range(1, len(ph)):
        d = ph[i] - ph[i-1]
        k = np.round(d/(2*np.pi))
        ph[i] -= 2*np.pi*k
        if abs(ph[i]-ph[i-1]) > 2.6:
            bad += 1
    return ph, bad

# ------------------------------------------------------------------
# parallel driver with auto-resolution
# ------------------------------------------------------------------
import numba as nb

def _auto_res(R1, R2):
    """Resolution so that the largest phase step stays below ~1.5 rad:
    max angular gradient ~ (5/4) sqrt(2) beta R2^{5/4}; radial span
    ~ sqrt(2) beta (R2^{5/4} - R1^{5/4})."""
    gmax = 1.25*np.sqrt(2.0)*BETA*R2**1.25
    ntheta = int(np.ceil(2*np.pi*gmax/1.5/24.0))*24     # multiple of nsec
    nrad = int(np.ceil(np.sqrt(2.0)*BETA*(R2**1.25 - R1**1.25)/1.5)) + 4
    return max(240, ntheta), max(16, nrad)

def run(R1=14.0, R2=22.0, ntheta=None, nrad=None, nsec=24, threads=None):
    if ntheta is None or nrad is None:
        at, ar = _auto_res(R1, R2)
        ntheta = ntheta or at
        nrad = nrad or ar
    if threads:
        nb.set_num_threads(threads)
    threads = nb.get_num_threads()
    th = np.linspace(0.0, 2*np.pi, ntheta, endpoint=False)
    rr = np.linspace(R1, R2, nrad)
    step = ntheta//nsec
    bidx = list(range(0, ntheta, step))
    print(f"# annulus [{R1}, {R2}], {ntheta} angular pts, "
          f"{nsec} sectors, {nrad} radial pts/line, {threads} threads")
    # ---- one big batched evaluation ------------------------------
    pts  = [R1*np.exp(1j*t) for t in th]
    pts += [R2*np.exp(1j*t) for t in th]
    for j in bidx:
        pts += [r*np.exp(1j*th[j]) for r in rr]
    print(f"#   {len(pts)} evaluations", flush=True)
    lg, ratio = sc.dlog_batch(np.array(pts, dtype=np.complex128))
    res = list(zip(lg, ratio))
    circ = {R1: res[:ntheta], R2: res[ntheta:2*ntheta]}
    rad = {}
    off = 2*ntheta
    for s, j in enumerate(bidx):
        rad[j] = [res[off + s*nrad + k][0] for k in range(nrad)]
    # ---- indicator + collapse ------------------------------------
    h1 = np.array([r[0].real for r in circ[R1]])/R1**1.25
    h2 = np.array([r[0].real for r in circ[R2]])/R2**1.25
    print(f"# CRG collapse: max|h(R1)-h(R2)| = {np.max(np.abs(h1-h2)):.4f}"
          f"   (mean |h| = {np.mean(np.abs(h2)):.3f})")
    # ---- sector windings -----------------------------------------
    print(f"\n{'sector':>8} {'theta range':>18} {'N':>4}")
    counts = []
    for s in range(nsec):
        j0, j1 = bidx[s], bidx[(s+1) % nsec]
        ph = []
        idx = list(range(j0, j0+step+1))
        ph += [circ[R2][k % ntheta][0].imag for k in idx]
        ph += [rad[j1 % ntheta][k].imag for k in range(nrad-1, -1, -1)]
        ph += [circ[R1][k % ntheta][0].imag for k in idx[::-1]]
        ph += [rad[j0][k].imag for k in range(nrad)]
        up, bad = unwrap(ph)
        N = (up[-1] - up[0])/(2*np.pi)
        counts.append(int(np.round(N)))
        flag = " *" if bad else ""
        print(f"{s:>8} [{th[j0]:.3f},{th[(j1) % ntheta]:.3f}] "
              f"{counts[-1]:>4}{flag}")
    print(f"# total zeros in annulus: {sum(counts)}"
          f"   ('*' = unwrap step >2.6 rad)")
    # ---- polish zeros (parallel over seeds) ----------------------
    print(f"\n{'wall zeros (polished)':>30}")
    seeds = []
    for s in range(nsec):
        if counts[s] == 0:
            continue
        j0 = bidx[s]
        for ts in (th[j0], th[(j0+step//2) % ntheta], th[(j0+step) % ntheta]):
            for r0 in np.linspace(R1+0.5, R2-0.5, max(2, abs(counts[s]))):
                seeds.append(r0*np.exp(1j*ts))
    zeros = []
    if seeds:
        aa, errs = sc.polish_batch(np.array(seeds, dtype=np.complex128))
        for a, err in zip(aa, errs):
            if R1 < abs(a) < R2 and err < 3e-5:
                if not any(abs(a-z) < 1e-4 for z in zeros):
                    zeros.append(a)
    for a in sorted(zeros, key=lambda z: (np.angle(z) % (2*np.pi), abs(z))):
        print(f"   {a.real:+12.6f} {a.imag:+12.6f}i   "
              f"|a|={abs(a):8.4f}  arg={np.angle(a):+.4f}")
    # ---- per-wall densities --------------------------------------
    if zeros:
        print(f"\n{'wall report':>12}")
        angs = np.angle(zeros)
        used = np.zeros(len(zeros), bool)
        dth = 2*np.pi/ntheta
        for i0 in range(len(zeros)):
            if used[i0]:
                continue
            grp = [j for j in range(len(zeros))
                   if abs(((angs[j]-angs[i0]+np.pi) % (2*np.pi))-np.pi) < 0.12]
            for j in grp:
                used[j] = True
            mods = sorted(abs(zeros[j]) for j in grp)
            tw = np.mean([angs[j] for j in grp])
            if len(mods) >= 2:
                dR54 = np.diff(np.array(mods)**1.25)
                dc = 2*np.pi/np.mean(dR54)
            else:
                dc = float('nan')
            k = int(np.round((tw % (2*np.pi))/dth)) % ntheta
            hp_p = (h2[(k+3) % ntheta]-h2[(k+1) % ntheta])/(2*dth)
            hp_m = (h2[(k-1) % ntheta]-h2[(k-3) % ntheta])/(2*dth)
            print(f"  theta = {tw:+.4f}: {len(grp)} zeros, "
                  f"spacing coeff dc = {dc:.4f} (rho*dc = {1.25*dc:.4f}), "
                  f"raw h' jump = {hp_p-hp_m:.4f}"
                  + ("   [control: beta = 0.9585]"
                     if abs(abs(tw)-np.pi) < 0.1 else ""))
    print("\n# CSV h(theta) at R2:")
    for t, v in zip(th, h2):
        print(f"{t:.5f},{v:.6f}")
    print("# CSV zeros:")
    for z in zeros:
        print(f"{z.real:.8f},{z.imag:.8f}")

if __name__ == "__main__":
    threads = None
    for flag in ("--threads", "--procs"):
        if flag in sys.argv:
            threads = int(sys.argv[sys.argv.index(flag)+1])
    if "--fast" in sys.argv:
        run(R1=10.0, R2=30.0, nsec=24, ntheta=480, nrad=48, threads=threads)
    else:
        run(threads=threads)
