//! Divide-and-conquer order basis (PM-Basis: Giorgi-Jeannerod-Villard 2003, Algorithm PM-Basis and Lemma 2.3;
//! Beckermann-Labahn 1994, Thm 6.1; Thomé 2002, Program 4.1 MSLGDC), in the column convention of [`super::bm`].
//!
//! `pmbasis(G, d, s)`: below the leaf size, the iterative step of [`super::bm::MBasis`] on a context (the residual
//! series `E = G P mod x^d` is updated alongside `P`, Thomé Thm 3.3). Above it: `P1 = pmbasis(G mod x^{d1}, d1, s)`,
//! `G2 = [x^{d1} .. x^{d-1}] (G P1)`, `P2 = pmbasis(G2, d - d1, s1)`, `P = P1 P2`. The leaf makes exactly the
//! choices of `MBasis::push` (columns by `(shifted degree, index)`, eliminations in that order, the first nonzero
//! residual entry as pivot, pivot columns times `x`), so by the transitivity lemma the result equals the iterative
//! basis exactly, not only up to a unimodular factor (design note §1.3).
//!
//! # Memory (design note §8)
//!
//! - The top-level `G = [S | -I]` is held as `S` alone (`b_u x b_v`); `G P1 = S P1_top - P1_bottom`.
//! - Subproblems take views (prefixes) of their parent's `G`, never copies; a residual `G2` is owned by its
//!   subproblem and freed as soon as that subproblem's own `G2` is formed.
//! - Only the generator is wanted at the top: the `b_v` columns of smallest shifted degree, rows `0 .. b_v`. So the
//!   products of the right spine form only those columns ([`Want`]), and the top product only those rows.
//! - Every product is told the bytes held around it, and fits its temporaries to the budget ([`super::pmat`]).

use super::pmat::{MulCfg, OverBudget, PMat, PRef, mul_range};
use crate::modp::field::PrimeField;

/// Order steps at or below which the leaf runs, for a basis of size `n = b_u + b_v` (measured on one node,
/// 20 Dec 2026, design §8.1: 32 is best at `n = 16`, 8-16 at `n = 64`).
pub(crate) fn leaf_size(n: usize) -> usize {
    (512 / n.max(1)).clamp(8, 64)
}

/// The budget in bytes for [`super::WiedemannOpts::bm_memory`]: the value if set, else three quarters of the
/// available memory (Linux `MemAvailable`, read now), else no limit.
pub(crate) fn budget(bm_memory: u64) -> usize {
    if bm_memory > 0 {
        return usize::try_from(bm_memory).unwrap_or(usize::MAX);
    }
    mem_available().map_or(usize::MAX, |a| a / 4 * 3)
}

/// `MemAvailable` of `/proc/meminfo`, in bytes.
fn mem_available() -> Option<usize> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = s.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kb: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    kb.checked_mul(1024)
}

/// The series matrix of a subproblem (`b_u x n`).
pub(crate) struct GIn<'a, E> {
    store: Store<'a, E>,
    /// `[S | -I]` with only `S` (`b_u x b_v`) stored
    seq: bool,
}

enum Store<'a, E> {
    Own(PMat<E>),
    Ref(PRef<'a, E>),
}

impl<'a, E: Copy> GIn<'a, E> {
    /// `[S | -I]` from `S` (`b_u x b_v`), owned (freed once the top-level `G2` is formed).
    pub(crate) fn seq(s: PMat<E>) -> Self {
        Self {
            store: Store::Own(s),
            seq: true,
        }
    }

    /// A dense residual, owned.
    pub(crate) fn dense(g: PMat<E>) -> Self {
        Self {
            store: Store::Own(g),
            seq: false,
        }
    }

    fn view(&self) -> PRef<'_, E> {
        match &self.store {
            Store::Own(m) => m.view(),
            Store::Ref(v) => *v,
        }
    }

    /// The first `d` coefficients, borrowed.
    fn prefix(&self, d: usize) -> GIn<'_, E> {
        GIn {
            store: Store::Ref(self.view().prefix(d)),
            seq: self.seq,
        }
    }

    /// Bytes this value owns.
    fn own_bytes(&self) -> usize {
        match &self.store {
            Store::Own(m) => m.bytes(),
            Store::Ref(_) => 0,
        }
    }

    fn rows(&self) -> usize {
        self.view().rows
    }

    /// `n`, the columns of `G`.
    fn n(&self) -> usize {
        let v = self.view();
        if self.seq { v.cols + v.rows } else { v.cols }
    }
}

/// What a subproblem must return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Want {
    /// the whole basis (`n x n`)
    All,
    /// the `b_v` columns of smallest `(shifted degree, index)` at the end, in that order (`n x b_v`)
    Cols(usize),
    /// those columns, rows `0 .. b_v` (`b_v x b_v`)
    Top(usize),
}

impl Want {
    fn child(self) -> Self {
        match self {
            Want::All => Want::All,
            Want::Cols(bv) | Want::Top(bv) => Want::Cols(bv),
        }
    }
}

/// The `bv` columns of smallest `(s_j, j)`, in that order.
pub(crate) fn gen_cols(s: &[usize], bv: usize) -> Vec<usize> {
    let mut o: Vec<usize> = (0..s.len()).collect();
    o.sort_by_key(|&j| (s[j], j));
    o.truncate(bv);
    o
}

/// `P` restricted as `want` asks (columns from the final shifts `s`).
fn select<E: Copy + Eq>(p: PMat<E>, want: Want, s: &[usize], z: E) -> PMat<E> {
    let (rows, bv) = match want {
        Want::All => return p,
        Want::Cols(bv) => (p.rows, bv),
        Want::Top(bv) => (bv, bv),
    };
    let cols = gen_cols(s, bv);
    let mut q = PMat::zeros(rows, cols.len(), p.len, z);
    for i in 0..rows {
        for (t, &j) in cols.iter().enumerate() {
            q.entry_mut(i, t).copy_from_slice(p.entry(i, j));
        }
    }
    q.trim(z);
    q
}

/// The leaf: `d` iterative order steps on `G` (`b_u x n`, coefficients `0 .. d` used), shifts `s` updated.
/// Returns `P` (`n x n`).
///
/// The choices are those of `MBasis::push`. Per step, the eliminations are first decided on the residual vectors
/// alone (which pivots, which factors: the residuals are all they depend on); then each column takes all its
/// updates `col_j -= sum fct col_p` in one pass with the field's lazy accumulation, the pivot columns in order (a
/// pivot's column is final once it is a pivot), then the other columns. Columns are coefficient-major, so the
/// live part is one range: `P`'s coefficients `0 ..= k` (degree at most `k` before step `k`), `E`'s `k .. d`. Exact
/// arithmetic: the same `P` as one elimination at a time.
pub(crate) fn leaf<F: PrimeField>(
    f: &F,
    g: &GIn<'_, F::Elem>,
    d: usize,
    s: &mut [usize],
) -> PMat<F::Elem> {
    let (bu, n) = (g.rows(), g.n());
    let gv = g.view();
    if d == 0 {
        let mut p = PMat::zeros(n, n, 1, f.zero());
        for j in 0..n {
            p.entry_mut(j, j)[0] = f.one();
        }
        return p;
    }
    let pl = d + 1;
    let bv = n - bu;
    // P by columns, coefficient-major: pc[j][k * n + row]; E likewise: ec[j][k * bu + row]
    let mut pc: Vec<Vec<F::Elem>> = (0..n)
        .map(|j| {
            let mut v = vec![f.zero(); n * pl];
            v[j] = f.one();
            v
        })
        .collect();
    let mut ec: Vec<Vec<F::Elem>> = (0..n)
        .map(|j| {
            let mut v = vec![f.zero(); bu * d];
            for i in 0..bu {
                if g.seq && j >= bv {
                    // the -I block
                    if j - bv == i {
                        v[i] = f.neg(f.one());
                    }
                    continue;
                }
                for (k, &c) in gv.entry(i, j).iter().take(d).enumerate() {
                    v[k * bu + i] = c;
                }
            }
            v
        })
        .collect();
    let lazy = f.lazy_terms().max(1) as usize;
    let mut acc = Vec::new();
    let mut terms: Vec<Vec<(usize, F::Elem)>> = vec![Vec::new(); n];
    for k in 0..d {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&j| (s[j], j));
        let mut res: Vec<Vec<F::Elem>> = (0..n)
            .map(|j| ec[j][k * bu..(k + 1) * bu].to_vec())
            .collect();
        // (column, pivot row, inverse of its pivot entry), in processing order
        let mut pivots: Vec<(usize, usize, F::Elem)> = Vec::new();
        for t in terms.iter_mut() {
            t.clear();
        }
        for &j in &order {
            let mut rj = core::mem::take(&mut res[j]);
            for &(pj, pr, inv) in &pivots {
                let c = rj[pr];
                if f.is_zero(c) {
                    continue;
                }
                let fct = f.mul(c, inv);
                for (x, y) in rj.iter_mut().zip(&res[pj]) {
                    *x = f.sub(*x, f.mul(fct, *y));
                }
                terms[j].push((pj, fct));
            }
            if let Some(pr) = rj.iter().position(|&x| !f.is_zero(x))
                && let Some(inv) = f.inv(rj[pr])
            {
                pivots.push((j, pr, inv));
            }
            res[j] = rj;
        }
        let (pw, e0) = ((k + 1) * n, k * bu);
        let update = |pcj: &mut [F::Elem],
                      ecj: &mut [F::Elem],
                      tj: &[(usize, F::Elem)],
                      pc: &[Vec<F::Elem>],
                      ec: &[Vec<F::Elem>],
                      acc: &mut Vec<F::Acc>| {
            combine(
                f,
                &mut pcj[..pw],
                tj.iter().map(|&(p, c)| (&pc[p][..pw], c)),
                acc,
                lazy,
            );
            combine(
                f,
                &mut ecj[e0..],
                tj.iter().map(|&(p, c)| (&ec[p][e0..], c)),
                acc,
                lazy,
            );
        };
        // pivot columns in order (each reads only earlier pivots, final by then), then the others (which read only
        // pivots); serial: a step is far too short for a parallel section
        let mut is_pivot = vec![false; n];
        for &(j, _, _) in &pivots {
            is_pivot[j] = true;
        }
        let rest = (0..n).filter(|&j| !is_pivot[j]);
        for j in pivots.iter().map(|x| x.0).chain(rest) {
            if !terms[j].is_empty() {
                let (mut pcj, mut ecj) = (core::mem::take(&mut pc[j]), core::mem::take(&mut ec[j]));
                update(&mut pcj, &mut ecj, &terms[j], &pc, &ec, &mut acc);
                pc[j] = pcj;
                ec[j] = ecj;
            }
        }
        for &(j, _, _) in &pivots {
            pc[j].rotate_right(n);
            pc[j][..n].fill(f.zero());
            ec[j].rotate_right(bu);
            ec[j][..bu].fill(f.zero());
            s[j] += 1;
        }
    }
    let mut p = PMat::zeros(n, n, pl, f.zero());
    for (j, col) in pc.iter().enumerate() {
        for i in 0..n {
            for (k, c) in p.entry_mut(i, j).iter_mut().enumerate() {
                *c = col[k * n + i];
            }
        }
    }
    p.trim(f.zero());
    p
}

/// `dst -= sum_t c_t src_t`, element-wise, with the field's lazy accumulation (`lazy` products per reduction).
fn combine<'a, F: PrimeField>(
    f: &F,
    dst: &mut [F::Elem],
    terms: impl Iterator<Item = (&'a [F::Elem], F::Elem)>,
    acc: &mut Vec<F::Acc>,
    lazy: usize,
) where
    F::Elem: 'a,
{
    acc.clear();
    acc.resize(dst.len(), f.acc_zero());
    let mut cnt = 0;
    for (src, c) in terms {
        if cnt == lazy {
            for (x, a) in dst.iter_mut().zip(acc.iter_mut()) {
                *x = f.sub(*x, f.acc_reduce(*a));
                *a = f.acc_zero();
            }
            cnt = 0;
        }
        for (a, &y) in acc.iter_mut().zip(src) {
            *a = f.acc_mul_add(*a, c, y);
        }
        cnt += 1;
    }
    if cnt > 0 {
        for (x, a) in dst.iter_mut().zip(acc.iter()) {
            *x = f.sub(*x, f.acc_reduce(*a));
        }
    }
}

/// The leaf as first written (one elimination at a time; dense `G`): the reference of the tests and the bench.
/// `d` iterative order steps on `G` (`b_u x n`, coefficients `0 .. d` used), shifts `s` updated.
/// Returns `P` (`n x n`).
#[cfg(test)]
pub(crate) fn leaf_ref<F: PrimeField>(
    f: &F,
    g: &PMat<F::Elem>,
    d: usize,
    s: &mut [usize],
) -> PMat<F::Elem> {
    let (bu, n) = (g.rows, g.cols);
    if d == 0 {
        let mut p = PMat::zeros(n, n, 1, f.zero());
        for j in 0..n {
            p.entry_mut(j, j)[0] = f.one();
        }
        return p;
    }
    let pl = d + 1;
    // P by columns: pc[j][row * pl + k]; E by columns: ec[j][row * d + k]
    let mut pc: Vec<Vec<F::Elem>> = (0..n)
        .map(|j| {
            let mut v = vec![f.zero(); n * pl];
            v[j * pl] = f.one();
            v
        })
        .collect();
    let mut ec: Vec<Vec<F::Elem>> = (0..n)
        .map(|j| {
            let mut v = vec![f.zero(); bu * d];
            for i in 0..bu {
                let e = g.entry(i, j);
                let m = e.len().min(d);
                v[i * d..i * d + m].copy_from_slice(&e[..m]);
            }
            v
        })
        .collect();
    for k in 0..d {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&j| (s[j], j));
        let mut res: Vec<Vec<F::Elem>> = (0..n)
            .map(|j| (0..bu).map(|i| ec[j][i * d + k]).collect())
            .collect();
        let mut pivots: Vec<(usize, usize)> = Vec::new();
        for &j in &order {
            for &(pj, pr) in &pivots {
                let c = res[j][pr];
                if f.is_zero(c) {
                    continue;
                }
                let Some(inv) = f.inv(res[pj][pr]) else {
                    continue;
                };
                let fct = f.mul(c, inv);
                let rp = res[pj].clone();
                for (x, y) in res[j].iter_mut().zip(&rp) {
                    *x = f.sub(*x, f.mul(fct, *y));
                }
                // col j -= fct col pj, in P (all coefficients) and E (coefficients >= k; below k both are zero)
                {
                    let (dst, src) = two_mut(&mut pc, j, pj);
                    for (x, y) in dst.iter_mut().zip(src.iter()) {
                        if !f.is_zero(*y) {
                            *x = f.sub(*x, f.mul(fct, *y));
                        }
                    }
                }
                let (dst, src) = two_mut(&mut ec, j, pj);
                for i in 0..bu {
                    let r = i * d + k..(i + 1) * d;
                    for (x, y) in dst[r.clone()].iter_mut().zip(&src[r]) {
                        if !f.is_zero(*y) {
                            *x = f.sub(*x, f.mul(fct, *y));
                        }
                    }
                }
            }
            if let Some(pr) = res[j].iter().position(|&x| !f.is_zero(x)) {
                pivots.push((j, pr));
            }
        }
        for &(j, _) in &pivots {
            for row in pc[j].chunks_mut(pl) {
                row.rotate_right(1);
                row[0] = f.zero();
            }
            for row in ec[j].chunks_mut(d) {
                row.rotate_right(1);
                row[0] = f.zero();
            }
            s[j] += 1;
        }
    }
    let mut p = PMat::zeros(n, n, pl, f.zero());
    for (j, col) in pc.iter().enumerate() {
        for i in 0..n {
            p.entry_mut(i, j)
                .copy_from_slice(&col[i * pl..(i + 1) * pl]);
        }
    }
    p.trim(f.zero());
    p
}

/// `(&mut v[a], &v[b])` for `a != b`.
#[cfg(test)]
fn two_mut<T>(v: &mut [T], a: usize, b: usize) -> (&mut T, &T) {
    debug_assert_ne!(a, b);
    if a < b {
        let (lo, hi) = v.split_at_mut(b);
        (&mut lo[a], &hi[0])
    } else {
        let (lo, hi) = v.split_at_mut(a);
        (&mut hi[0], &lo[b])
    }
}

/// `G2 = [x^lo .. x^hi) (G P1)`. For `G = [S | -I]`: `S P1_top - P1_bottom`; if the product folded coefficient
/// `c - T` onto `c` (`alias`), that coefficient of `S P1_top` equals `P1_bottom`'s there (`G P1 = 0 mod x^lo`), so it
/// is subtracted too.
fn middle<F: PrimeField>(
    f: &F,
    g: &GIn<'_, F::Elem>,
    p1: &PMat<F::Elem>,
    lo: usize,
    hi: usize,
    held: usize,
    cfg: &MulCfg,
) -> Result<PMat<F::Elem>, OverBudget> {
    let gv = g.view().prefix(hi);
    if !g.seq {
        return Ok(mul_range(f, gv, p1.view(), lo, hi, true, held, cfg)?.m);
    }
    let (bu, bv) = (gv.rows, gv.cols);
    let pv = p1.view();
    let prod = mul_range(f, gv, pv.row_range(0, bv), lo, hi, true, held, cfg)?;
    let mut m = prod.m;
    let n = hi - lo;
    for i in 0..bu {
        for j in 0..m.cols {
            let src = p1.entry(bv + i, j);
            let dst = m.entry_mut(i, j);
            for (s, d) in dst.iter_mut().enumerate().take(n) {
                let c = lo + s;
                if let Some(&v) = src.get(c) {
                    *d = f.sub(*d, v);
                }
                if let Some(t) = prod.alias
                    && c >= t
                    && let Some(&v) = src.get(c - t)
                {
                    *d = f.sub(*d, v);
                }
            }
        }
    }
    Ok(m)
}

/// The order-`d` basis of `G` (`b_u x n`) for the shifts `s` (updated to the output's shifted degrees), restricted as
/// `want` asks. `held`: bytes held by the callers, `G`'s storage included.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pmbasis<F: PrimeField>(
    f: &F,
    g: GIn<'_, F::Elem>,
    d: usize,
    s: &mut [usize],
    cfg: &MulCfg,
    leaf_size: usize,
    want: Want,
    held: usize,
) -> Result<PMat<F::Elem>, OverBudget> {
    if d <= leaf_size.max(1) {
        let p = timed!(0, leaf(f, &g, d, s));
        drop(g);
        return Ok(select(p, want, s, f.zero()));
    }
    let d1 = d / 2;
    let p1 = pmbasis(f, g.prefix(d1), d1, s, cfg, leaf_size, Want::All, held)?;
    trace_mark!(g.view().bytes(), "pmb d={d} P1 len={}", p1.len);
    let g2 = middle(f, &g, &p1, d1, d, held + p1.bytes(), cfg)?;
    let held = held - g.own_bytes();
    drop(g);
    trace_mark!(g2.bytes(), "pmb d={d} G2");
    let (pb, gb) = (p1.bytes(), g2.bytes());
    let p2 = pmbasis(
        f,
        GIn::dense(g2),
        d - d1,
        s,
        cfg,
        leaf_size,
        want.child(),
        held + pb + gb,
    )?;
    trace_mark!(p2.bytes(), "pmb d={d} P2 len={}", p2.len);
    let held = held + pb + p2.bytes();
    let a = match want {
        Want::Top(bv) => p1.view().row_range(0, bv),
        _ => p1.view(),
    };
    let hi = p1.len + p2.len - 1;
    let mut p = mul_range(f, a, p2.view(), 0, hi, false, held, cfg)?.m;
    drop((p1, p2));
    p.trim(f.zero());
    trace_mark!(p.bytes(), "pmb d={d} P len={}", p.len);
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::field::{Barrett31, Mersenne61};

    fn rnd(st: &mut u64) -> u64 {
        *st ^= *st << 13;
        *st ^= *st >> 7;
        *st ^= *st << 17;
        *st
    }

    /// `S` (`b_u x b_v`) and the dense `[S | -I]`.
    fn series<F: PrimeField>(
        f: &F,
        bu: usize,
        bv: usize,
        d: usize,
        st: &mut u64,
    ) -> (PMat<F::Elem>, PMat<F::Elem>) {
        let n = bu + bv;
        let mut sm = PMat::zeros(bu, bv, d, f.zero());
        for x in sm.data.iter_mut() {
            *x = f.from_u64(rnd(st));
        }
        let mut g = PMat::zeros(bu, n, d, f.zero());
        for i in 0..bu {
            for j in 0..bv {
                g.entry_mut(i, j).copy_from_slice(sm.entry(i, j));
            }
            g.entry_mut(i, bv + i)[0] = f.neg(f.one());
        }
        (sm, g)
    }

    fn run<F: PrimeField>(f: &F, bu: usize, bv: usize, d: usize, st: &mut u64) {
        let n = bu + bv;
        let (sm, g) = series(f, bu, bv, d, st);
        let s0: Vec<usize> = (0..n).map(|j| usize::from(j >= bv)).collect();
        let mut s_leaf = s0.clone();
        let want = leaf(f, &GIn::dense(g.clone()), d, &mut s_leaf);
        let mut s_ref = s0.clone();
        assert_eq!(leaf_ref(f, &g, d, &mut s_ref), want);
        assert_eq!(s_ref, s_leaf);
        let mut s_seq = s0.clone();
        assert_eq!(leaf(f, &GIn::seq(sm.clone()), d, &mut s_seq), want);
        assert_eq!(s_seq, s_leaf);
        for ls in [1, 2, 3, 5, 8, d] {
            for (ntt, block) in [(usize::MAX, 0), (1, 0), (1, 1), (1, 3), (2, 2)] {
                for seq in [false, true] {
                    for wk in [Want::All, Want::Cols(bv), Want::Top(bv)] {
                        let cfg = MulCfg {
                            kara_from: 2,
                            ntt_from: ntt,
                            block,
                            ..MulCfg::new(0, ls % 2 == 0)
                        };
                        let gi = if seq {
                            GIn::seq(sm.clone())
                        } else {
                            GIn::dense(g.clone())
                        };
                        let held = gi.own_bytes();
                        let mut s = s0.clone();
                        let got = pmbasis(f, gi, d, &mut s, &cfg, ls, wk, held).unwrap();
                        let exp = select(want.clone(), wk, &s_leaf, f.zero());
                        assert_eq!(
                            got, exp,
                            "bu {bu} bv {bv} d {d} leaf {ls} ntt {ntt} block {block} seq {seq} {wk:?}"
                        );
                        assert_eq!(s, s_leaf);
                    }
                }
            }
        }
    }

    #[test]
    fn leaf_and_recursion_agree() {
        // random G (b_u x n): the recursion at every leaf size, product path, block width, input form and
        // restriction must equal the plain leaf
        let f = Barrett31::new(1_000_003).unwrap();
        let mut st = 99u64;
        for &(bu, bv, d) in &[(1, 1, 9), (2, 2, 17), (2, 3, 40), (3, 2, 33), (3, 3, 71)] {
            run(&f, bu, bv, d, &mut st);
        }
        // three primes and CRT (p = 2^61 - 1), odd lengths
        let m = Mersenne61;
        for &(bu, bv, d) in &[(2, 2, 37), (3, 2, 65)] {
            run(&m, bu, bv, d, &mut st);
        }
    }

    /// `BM_BENCH=leaf`: the leaf against the reference leaf (`cargo test --profile release-dev --features modp --lib
    /// -- --ignored --nocapture bench_leaf`).
    #[test]
    #[ignore]
    fn bench_leaf() {
        if std::env::var("BM_BENCH").map_or(true, |v| v != "leaf") {
            return;
        }
        let f = Mersenne61;
        let mut st = 3u64;
        for &(b, d, reps) in &[(8usize, 32usize, 400usize), (32, 8, 400)] {
            let n = 2 * b;
            let (sm, g) = series(&f, b, b, d, &mut st);
            let s0: Vec<usize> = (0..n).map(|j| usize::from(j >= b)).collect();
            let t0 = std::time::Instant::now();
            for _ in 0..reps {
                let mut s = s0.clone();
                std::hint::black_box(leaf_ref(&f, &g, d, &mut s));
            }
            let t_ref = t0.elapsed().as_secs_f64() / reps as f64;
            let t0 = std::time::Instant::now();
            for _ in 0..reps {
                let mut s = s0.clone();
                std::hint::black_box(leaf(&f, &GIn::seq(sm.clone()), d, &mut s));
            }
            let t_new = t0.elapsed().as_secs_f64() / reps as f64;
            println!(
                "LEAF b={b} d={d} ref_ms={:.3} new_ms={:.3}",
                t_ref * 1e3,
                t_new * 1e3
            );
        }
    }

    #[test]
    fn budget_is_refused_collectively_not_by_oom() {
        let f = Mersenne61;
        let mut st = 7u64;
        let (sm, _) = series(&f, 3, 3, 400, &mut st);
        let s0: Vec<usize> = (0..6).map(|j| usize::from(j >= 3)).collect();
        let held = sm.bytes();
        let tiny = MulCfg {
            ntt_from: 1,
            ..MulCfg::new(0, false)
        }
        .with_budget(held + 1024);
        let mut s = s0.clone();
        let e = pmbasis(&f, GIn::seq(sm), 400, &mut s, &tiny, 8, Want::Top(3), held).unwrap_err();
        assert!(e.need > e.budget);
        assert_eq!(budget(12345), 12345);
        assert!(budget(0) > 0);
    }
}
