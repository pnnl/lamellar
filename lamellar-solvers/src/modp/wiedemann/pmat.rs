//! Dense polynomial matrices over `F_p` and their exact products: schoolbook (lazy accumulation), Karatsuba, and
//! the NTT (three primes and CRT, or one transform mod `p` when `p` is NTT-friendly). Every path gives the same
//! residues (exact arithmetic); the thresholds only choose the path (design note §3).
//!
//! # The NTT product and its memory (design note §8)
//!
//! `C = A B` (`A: r x K`, `B: K x c`) restricted to the coefficients `lo .. hi` is computed one block of `w` output
//! columns at a time. Per prime, the `r K` transforms of `A` are formed once and kept; per block, the `K w`
//! transforms of the block's columns of `B` are formed, multiplied pointwise into `r w` transforms, inverted, and
//! the wanted coefficients kept as residues; the block's residues are reconstructed (CRT) straight into `C`. So the
//! temporaries are the transforms of `A` plus one block, not the `r c` residues of every prime of the whole
//! product. Two orders are modelled and the smaller taken: all primes' `A` transforms kept and the block loop
//! outside ("block outer"), or one prime at a time with the residues of the earlier primes kept for all of `C`
//! ("prime outer"). For a full product (`lo = 0`), `B` may also be split by degree into `np` pieces (overlap-add of
//! the residues), which shortens the transform when `la + lb` lies just above a power of two. The width `w` is
//! chosen against a memory budget ([`MulCfg::budget`]); an output column's value does not depend on `w`, the order or
//! the schedule, so results are bitwise those of the unblocked product.
//!
//! Transforms are stored in panels: for each row of `A` (column of `B`) the `K` transforms are grouped by 8 inner
//! indices, point-major (`[l / 8][t][l % 8]`), so the pointwise product of a range of points reads contiguous memory
//! and a 2x2 tile of outputs reuses each loaded value twice. Sums of products of residues below `q < 2^62` are
//! accumulated in `u128` and folded every 16 terms, reduced without division ([`ntt::Modq::reduce128`]).

use super::ntt::{self, CrtField, Plan};
use crate::modp::field::PrimeField;

/// Schoolbook below this shorter-input length, Karatsuba from it (measured on one 64-core node, 20 Dec 2026, design
/// §8.1: Karatsuba gains at most ~25% over the lazy schoolbook, from about 192 coefficients).
pub(crate) const KARA_FROM: usize = 160;
/// The default NTT threshold (`BmMethod::DivideAndConquer { ntt_from: 0 }`), by inner dimension `K` of the product
/// (measured, design §8.1): the NTT wins from about 96 coefficients at `K = 64` (`b = 32`) and from about 512 at
/// `K = 16` (`b = 8`).
pub(crate) fn ntt_from_default(k_inner: usize) -> usize {
    if k_inner >= 48 {
        80
    } else if k_inner >= 24 {
        192
    } else {
        448
    }
}

/// Below this much work (`rows K cols T`) the NTT path runs serially (rayon overhead).
const PAR_MIN_WORK: usize = 1 << 18;

/// The default block width target: wide enough that each value of `A`'s transforms loaded for a block serves
/// `w` outputs (memory traffic), narrow enough to keep the block's temporaries small.
const BLOCK_TARGET: usize = 16;

/// Products whose unblocked NTT temporaries stay below this, or below half of what is held around them, are not
/// blocked (`w = c`): blocks add parallel sections (each a wake-up of the pool), and such products do not set the
/// peak (the top-level ones do, design §8).
const SMALL_PRODUCT: usize = 64 << 20;

/// Points per pointwise task (a multiple of 8).
const PW_TASK: usize = 64;

/// Transforms up to this length take the fused pointwise-and-inverse path: a task is one output row times up to four
/// columns over all points (its row of `A`'s transforms, `kk T` values, stays in L2), so no pointwise buffer and one
/// parallel section fewer per prime and block. Longer ones go by ranges of points ([`pointwise`]).
const FUSED_MAX_T: usize = 1024;

/// Which product to use, and the memory it may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MulCfg {
    pub(crate) kara_from: usize,
    /// 0 = by the inner dimension ([`ntt_from_default`])
    pub(crate) ntt_from: usize,
    pub(crate) par: bool,
    /// Bytes the BM may hold in all: its inputs and bases, the product outputs and their temporaries (not the
    /// caller's sequence). `usize::MAX`: no limit.
    pub(crate) budget: usize,
    /// The NTT column block width; 0 = by the budget and [`BLOCK_TARGET`] (tests force other widths).
    pub(crate) block: usize,
    /// Pieces of `B` for a full NTT product; 0 = by cost (tests force others).
    pub(crate) pieces: usize,
}

impl MulCfg {
    pub(crate) fn new(ntt_from: usize, par: bool) -> Self {
        Self {
            kara_from: KARA_FROM,
            ntt_from,
            par,
            budget: usize::MAX,
            block: 0,
            pieces: 0,
        }
    }

    pub(crate) fn with_budget(mut self, budget: usize) -> Self {
        self.budget = budget;
        self
    }
}

/// The memory budget is too small for the smallest configuration of a product: `need` bytes (with what is held).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OverBudget {
    pub(crate) need: usize,
    pub(crate) budget: usize,
}

/// A `rows x cols` polynomial matrix, every entry of length `len` (coefficients low degree first, zero padded),
/// entry-major: `data[(i * cols + j) * len + k]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PMat<E> {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) len: usize,
    pub(crate) data: Vec<E>,
}

impl<E: Copy> PMat<E> {
    pub(crate) fn zeros(rows: usize, cols: usize, len: usize, z: E) -> Self {
        Self {
            rows,
            cols,
            len,
            data: vec![z; rows * cols * len],
        }
    }

    #[inline]
    pub(crate) fn entry(&self, i: usize, j: usize) -> &[E] {
        let o = (i * self.cols + j) * self.len;
        &self.data[o..o + self.len]
    }

    #[inline]
    pub(crate) fn entry_mut(&mut self, i: usize, j: usize) -> &mut [E] {
        let o = (i * self.cols + j) * self.len;
        &mut self.data[o..o + self.len]
    }

    /// Bytes of the coefficients.
    pub(crate) fn bytes(&self) -> usize {
        self.data.len() * core::mem::size_of::<E>()
    }

    /// The whole matrix as a view.
    pub(crate) fn view(&self) -> PRef<'_, E> {
        PRef {
            rows: self.rows,
            cols: self.cols,
            len: self.len,
            stride: self.len,
            pcols: self.cols,
            cmap: None,
            data: &self.data,
        }
    }

    /// Coefficients `lo .. hi` of every entry (zero beyond `len`).
    #[cfg(test)]
    pub(crate) fn slice(&self, lo: usize, hi: usize, z: E) -> Self {
        let n = hi.saturating_sub(lo);
        let mut r = Self::zeros(self.rows, self.cols, n, z);
        for i in 0..self.rows {
            for j in 0..self.cols {
                let src = self.entry(i, j);
                let dst = r.entry_mut(i, j);
                for (k, d) in dst.iter_mut().enumerate() {
                    if let Some(&v) = src.get(lo + k) {
                        *d = v;
                    }
                }
            }
        }
        r
    }
}

impl<E: Copy + Eq> PMat<E> {
    /// Shrink `len` to one more than the largest degree (at least 1), in place (no second copy).
    pub(crate) fn trim(&mut self, z: E) {
        let mut m = 0;
        for e in self.data.chunks(self.len.max(1)) {
            if let Some(k) = e.iter().rposition(|&c| c != z) {
                m = m.max(k + 1);
            }
        }
        let m = m.max(1);
        if m < self.len {
            let ents = self.rows * self.cols;
            for e in 1..ents {
                self.data.copy_within(e * self.len..e * self.len + m, e * m);
            }
            self.data.truncate(ents * m);
            self.data.shrink_to_fit();
            self.len = m;
        }
    }
}

/// A borrowed view of a [`PMat`]: a range of its rows, a selection of its columns, a prefix of each entry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PRef<'a, E> {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    /// coefficients used of each entry (`<= stride`)
    pub(crate) len: usize,
    stride: usize,
    /// columns of the underlying matrix
    pcols: usize,
    /// view column `j` is column `cmap[j]` of the underlying matrix (identity if `None`)
    cmap: Option<&'a [usize]>,
    data: &'a [E],
}

impl<'a, E: Copy> PRef<'a, E> {
    #[inline]
    pub(crate) fn entry(&self, i: usize, j: usize) -> &'a [E] {
        let pj = match self.cmap {
            Some(m) => m[j],
            None => j,
        };
        let o = (i * self.pcols + pj) * self.stride;
        &self.data[o..o + self.len]
    }

    /// The first `d` coefficients of every entry.
    pub(crate) fn prefix(mut self, d: usize) -> Self {
        self.len = self.len.min(d);
        self
    }

    /// Rows `r0 .. r1`.
    pub(crate) fn row_range(mut self, r0: usize, r1: usize) -> Self {
        debug_assert!(r0 <= r1 && r1 <= self.rows);
        let w = self.pcols * self.stride;
        self.data = &self.data[r0 * w..r1 * w];
        self.rows = r1 - r0;
        self
    }

    /// Bytes of the coefficients the view uses.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.rows * self.cols * self.len * core::mem::size_of::<E>()
    }
}

#[cfg(feature = "rayon")]
fn threads(par: bool) -> usize {
    if par {
        rayon::current_num_threads().max(1)
    } else {
        1
    }
}

#[cfg(not(feature = "rayon"))]
fn threads(_par: bool) -> usize {
    1
}

/// `g(scratch, item)` for every item, in parallel with one scratch per rayon split (`init`), or in order.
pub(crate) fn for_each_init<T: Send, S, I, G>(par: bool, items: Vec<T>, init: I, g: G)
where
    I: Fn() -> S + Sync + Send,
    G: Fn(&mut S, T) + Sync + Send,
{
    #[cfg(feature = "rayon")]
    if par {
        use rayon::prelude::*;
        // about four jobs per thread: finer splits cost more in steals and wake-ups than they gain in balance
        let min = items.len() / (4 * rayon::current_num_threads().max(1));
        items
            .into_par_iter()
            .with_min_len(min.max(1))
            .for_each_init(init, g);
        return;
    }
    let _ = par;
    let mut s = init();
    for it in items {
        g(&mut s, it);
    }
}

/// `r[lo..] += a * b` restricted to coefficients `lo .. lo + r.len()` (schoolbook, lazy accumulation).
fn school_into<F: PrimeField>(f: &F, a: &[F::Elem], b: &[F::Elem], lo: usize, r: &mut [F::Elem]) {
    if a.is_empty() || b.is_empty() {
        return;
    }
    let lazy = f.lazy_terms().max(1) as usize;
    for (t, rt) in r.iter_mut().enumerate() {
        let c = lo + t;
        // k ranges over max(0, c - (lb-1)) ..= min(c, la-1)
        let k0 = c.saturating_sub(b.len() - 1);
        let k1 = c.min(a.len() - 1);
        if k0 > k1 {
            continue;
        }
        let mut acc = f.acc_zero();
        let mut cnt = 0;
        let mut s = *rt;
        for k in k0..=k1 {
            acc = f.acc_mul_add(acc, a[k], b[c - k]);
            cnt += 1;
            if cnt == lazy {
                s = f.add(s, f.acc_reduce(acc));
                acc = f.acc_zero();
                cnt = 0;
            }
        }
        *rt = f.add(s, f.acc_reduce(acc));
    }
}

/// Full product of two polynomials of the same length `m` by Karatsuba (schoolbook below `from`), into `out` of
/// length `2m - 1`.
fn kara_eq<F: PrimeField>(f: &F, a: &[F::Elem], b: &[F::Elem], from: usize, out: &mut [F::Elem]) {
    let m = a.len();
    debug_assert_eq!(b.len(), m);
    debug_assert_eq!(out.len(), 2 * m - 1);
    if m < from.max(2) {
        out.fill(f.zero());
        school_into(f, a, b, 0, out);
        return;
    }
    let h = m.div_ceil(2);
    let (a0, a1) = a.split_at(h);
    let (b0, b1) = b.split_at(h);
    let mut z0 = vec![f.zero(); 2 * h - 1];
    kara_eq(f, a0, b0, from, &mut z0);
    let l1 = m - h;
    let mut z2 = vec![f.zero(); 2 * l1 - 1];
    kara_eq(f, a1, b1, from, &mut z2);
    let sa: Vec<F::Elem> = (0..h)
        .map(|i| f.add(a0[i], a1.get(i).copied().unwrap_or(f.zero())))
        .collect();
    let sb: Vec<F::Elem> = (0..h)
        .map(|i| f.add(b0[i], b1.get(i).copied().unwrap_or(f.zero())))
        .collect();
    let mut z1 = vec![f.zero(); 2 * h - 1];
    kara_eq(f, &sa, &sb, from, &mut z1);
    for (i, v) in z0.iter().enumerate() {
        z1[i] = f.sub(z1[i], *v);
    }
    for (i, v) in z2.iter().enumerate() {
        z1[i] = f.sub(z1[i], *v);
    }
    out.fill(f.zero());
    for (i, v) in z0.iter().enumerate() {
        out[i] = f.add(out[i], *v);
    }
    for (i, v) in z1.iter().enumerate() {
        out[h + i] = f.add(out[h + i], *v);
    }
    for (i, v) in z2.iter().enumerate() {
        out[2 * h + i] = f.add(out[2 * h + i], *v);
    }
}

/// `r += [x^lo ..) (a * b)` by Karatsuba on chunks of the longer input of the shorter's length.
fn kara_into<F: PrimeField>(
    f: &F,
    a: &[F::Elem],
    b: &[F::Elem],
    lo: usize,
    from: usize,
    r: &mut [F::Elem],
) {
    let (s, l) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let m = s.len();
    if m == 0 {
        return;
    }
    let mut prod = vec![f.zero(); 2 * m - 1];
    let mut chunk = vec![f.zero(); m];
    let hi = lo + r.len();
    let mut off = 0;
    while off < l.len() {
        // this chunk contributes to coefficients off .. off + 2m - 1
        if off + 2 * m - 1 > lo && off < hi {
            let n = (l.len() - off).min(m);
            chunk[..n].copy_from_slice(&l[off..off + n]);
            chunk[n..].fill(f.zero());
            kara_eq(f, s, &chunk, from, &mut prod);
            for (t, &v) in prod.iter().enumerate() {
                let c = off + t;
                if c >= lo && c < hi {
                    r[c - lo] = f.add(r[c - lo], v);
                }
            }
        }
        off += m;
    }
}

/// The product path for two inputs whose shorter length is `short`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Path {
    School,
    Kara,
    Ntt,
}

pub(crate) fn path_for(cfg: &MulCfg, short: usize, k_inner: usize) -> Path {
    let nf = if cfg.ntt_from == 0 {
        ntt_from_default(k_inner)
    } else {
        cfg.ntt_from
    };
    if short >= nf {
        Path::Ntt
    } else if short >= cfg.kara_from {
        Path::Kara
    } else {
        Path::School
    }
}

/// A product: coefficients `lo .. hi` of `A B`, and the cyclic length `T` if coefficients `c - T` (`c >= T`) were
/// folded onto `c` (only with `low_zero`, see [`mul_range`]).
pub(crate) struct Prod<E> {
    pub(crate) m: PMat<E>,
    pub(crate) alias: Option<usize>,
}

fn check_budget(need: usize, cfg: &MulCfg) -> Result<(), OverBudget> {
    if need > cfg.budget {
        Err(OverBudget {
            need,
            budget: cfg.budget,
        })
    } else {
        Ok(())
    }
}

/// Coefficients `lo .. hi` of `A B` (`A: r x K`, `B: K x c`). `held`: bytes already held (inputs included) for the
/// budget.
///
/// `low_zero`: the caller accepts that, on the NTT path, coefficient `c` of the result may include the exact
/// coefficient `c - T` of the product for `c >= T` (`T` = [`Prod::alias`]; `c - T < lo` always). That is the case
/// of the PM-basis middle product `G P1`, whose coefficients below `lo` vanish mod `p`, and it allows a cyclic
/// transform as short as `max(full - lo, hi - lo)` instead of `max(full - lo, hi)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mul_range<F: PrimeField>(
    f: &F,
    a: PRef<'_, F::Elem>,
    b: PRef<'_, F::Elem>,
    lo: usize,
    hi: usize,
    low_zero: bool,
    held: usize,
    cfg: &MulCfg,
) -> Result<Prod<F::Elem>, OverBudget> {
    assert_eq!(a.cols, b.rows);
    let short = a.len.min(b.len);
    let p = match path_for(cfg, short, a.cols) {
        Path::Ntt => mul_range_ntt(f, a, b, lo, hi, low_zero, held, cfg)?,
        p => {
            let out = a.rows * b.cols * hi.saturating_sub(lo) * core::mem::size_of::<F::Elem>();
            check_budget(held + out, cfg)?;
            Prod {
                m: timed!(
                    if p == Path::Kara { 2 } else { 1 },
                    mul_range_poly(f, a, b, lo, hi, p == Path::Kara, cfg)
                ),
                alias: None,
            }
        }
    };
    Ok(p)
}

/// Coefficients `lo .. hi` of `A B` by schoolbook or Karatsuba per entry pair (rayon over output entries).
pub(crate) fn mul_range_poly<F: PrimeField>(
    f: &F,
    a: PRef<'_, F::Elem>,
    b: PRef<'_, F::Elem>,
    lo: usize,
    hi: usize,
    kara: bool,
    cfg: &MulCfg,
) -> PMat<F::Elem> {
    let (r, kk, c) = (a.rows, a.cols, b.cols);
    let n = hi.saturating_sub(lo);
    let mut out = PMat::zeros(r, c, n, f.zero());
    if n == 0 {
        return out;
    }
    let par = cfg.par && r * kk * c * a.len.min(b.len) * a.len.max(b.len) >= PAR_MIN_WORK;
    let items: Vec<(usize, &mut [F::Elem])> = out.data.chunks_mut(n).enumerate().collect();
    for_each_init(
        par,
        items,
        || (),
        |_, (e, dst)| {
            let (i, j) = (e / c, e % c);
            for l in 0..kk {
                let (x, y) = (a.entry(i, l), b.entry(l, j));
                if kara {
                    kara_into(f, x, y, lo, cfg.kara_from, dst);
                } else {
                    school_into(f, x, y, lo, dst);
                }
            }
        },
    );
    out
}

/// The shape of one NTT product: transform length, pieces of `B`, primes, loop order and block width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NttShape {
    /// transform length
    pub(crate) t: usize,
    /// pieces of `B` (by degree) and their length
    pub(crate) np: usize,
    pub(crate) h: usize,
    /// primes (1 = one transform mod `p`)
    pub(crate) k: usize,
    /// a root of unity of order `t` mod `p` when `p` is NTT-friendly
    pub(crate) direct: Option<u64>,
    /// all primes' transforms of `A` kept, blocks outside (else one prime at a time)
    pub(crate) block_outer: bool,
    /// output columns per block
    pub(crate) w: usize,
    /// modelled peak of the call: `held` + output + temporaries (bytes)
    pub(crate) peak: usize,
}

/// The modelled bytes of an NTT product's temporaries, apart from its output (design §8): `(fixed, per output
/// column of a block)`.
#[allow(clippy::too_many_arguments)]
fn ntt_mem(
    r: usize,
    kk: usize,
    c: usize,
    n: usize,
    t: usize,
    k: usize,
    block_outer: bool,
    threads: usize,
) -> (usize, usize) {
    let ta = r * kk * t * 8;
    // one transform-length scratch per thread (forward and inverse), and the twiddle tables
    let scratch = threads * t * 8 + k * 2 * t * 8;
    let fixed = if block_outer {
        k * ta
    } else {
        ta + (k - 1) * r * c * n * 8
    };
    // per block column: the K transforms of B's column, the r pointwise products (unless fused), the residues
    let res = if block_outer { k } else { 1 };
    let pb = if t > FUSED_MAX_T { r * t * 8 } else { 0 };
    let col = kk * t * 8 + pb + res * r * n * 8;
    (fixed + scratch, col)
}

/// The NTT shape for coefficients `lo .. hi` of a product with the given dimensions, against `cfg.budget` with
/// `held + out_bytes` already counted. `hi` is at most `la + lb - 1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ntt_shape(
    p: u64,
    (r, kk, c): (usize, usize, usize),
    (la, lb): (usize, usize),
    lo: usize,
    hi: usize,
    low_zero: bool,
    held: usize,
    out_bytes: usize,
    cfg: &MulCfg,
) -> Result<Option<NttShape>, OverBudget> {
    let full = la + lb - 1;
    let n = hi - lo;
    let threads = threads(cfg.par);
    let mut cands: Vec<(u128, NttShape)> = Vec::new();
    let max_np = if low_zero { 1 } else { 8.min(lb) };
    let nps = match cfg.pieces {
        0 => 1..=max_np,
        k => k.min(max_np)..=k.min(max_np),
    };
    let mut last_t = 0;
    for np in nps {
        let h = lb.div_ceil(np);
        if h * (np - 1) >= lb {
            continue;
        }
        let need = if np == 1 {
            if low_zero {
                // c - T < lo for c < hi, and no c - 2T >= 0
                (full - lo).max(n).max(hi.div_ceil(2))
            } else {
                (full - lo).max(hi)
            }
        } else {
            la + h - 1
        };
        let t = need.max(2).next_power_of_two();
        if t == last_t || t.trailing_zeros() > ntt::MAX_LOG_LEN {
            continue;
        }
        last_t = t;
        let direct = ntt::direct_root(p, t);
        let k = if direct.is_some() {
            1
        } else {
            // the products summed into one reconstructed integer: K times the pairs (x, y) of coefficients with
            // x + y = c (mod T) for c in range: at most min(lb ceil(la/T), la ceil(lb/T)) when the transform folds
            // (np = 1), min(la, lb) otherwise (pieces are added as residues, the integer is the exact coefficient)
            let pairs = if np == 1 {
                (lb * la.div_ceil(t)).min(la * lb.div_ceil(t))
            } else {
                la.min(lb)
            };
            match ntt::primes_for(p, kk as u128 * pairs as u128) {
                Some(k) => k,
                None => continue,
            }
        };
        let lg = t.trailing_zeros() as u128;
        let (t1, np1) = (t as u128, np as u128);
        let cost = np1 * t1 * (r * kk * c) as u128
            + (r * kk) as u128 * t1 * lg / 2
            + np1 * ((kk * c + r * c) as u128) * t1 * lg / 2;
        let shape = NttShape {
            t,
            np,
            h,
            k,
            direct,
            block_outer: true,
            w: c,
            peak: 0,
        };
        cands.push((cost * k as u128, shape));
    }
    if cands.is_empty() {
        return Ok(None);
    }
    cands.sort_by_key(|x| x.0);
    let base = held + out_bytes;
    // the widest block (<= c) that fits, and the mode, for a shape
    let fit = |s: &NttShape| -> (usize, bool, usize) {
        let mut best = (0, true, usize::MAX);
        for bo in [true, false] {
            if s.k == 1 && !bo {
                continue;
            }
            let (fixed, col) = ntt_mem(r, kk, c, n, s.t, s.k, bo, threads);
            let min_need = base + fixed + col;
            let w = if cfg.budget == usize::MAX {
                c
            } else if min_need > cfg.budget {
                0
            } else {
                ((cfg.budget - base - fixed) / col).min(c)
            };
            if w > best.0 || (w == best.0 && min_need < best.2) {
                best = (w, bo, min_need);
            }
        }
        best
    };
    let target = |s: &NttShape, bo: bool| -> usize {
        if cfg.block > 0 {
            return cfg.block.min(c);
        }
        let (fixed, col) = ntt_mem(r, kk, c, n, s.t, s.k, bo, threads);
        if fixed + col * c <= SMALL_PRODUCT.max(held / 2) {
            c
        } else {
            BLOCK_TARGET.min(c)
        }
    };
    let finish = |mut s: NttShape, w: usize, bo: bool| -> NttShape {
        let (fixed, col) = ntt_mem(r, kk, c, n, s.t, s.k, bo, threads);
        s.block_outer = bo;
        s.w = w;
        s.peak = base + fixed + col * w;
        s
    };
    // cheapest shape that fits at its target width, else the cheapest that fits at all (narrower blocks)
    for (_, s) in &cands {
        let (wmax, bo, _) = fit(s);
        let tw = target(s, bo);
        if wmax >= tw {
            return Ok(Some(finish(*s, tw, bo)));
        }
    }
    for (_, s) in &cands {
        let (wmax, bo, _) = fit(s);
        if wmax >= 1 {
            return Ok(Some(finish(*s, wmax, bo)));
        }
    }
    let need = cands
        .iter()
        .map(|(_, s)| fit(s).2)
        .min()
        .unwrap_or(usize::MAX);
    Err(OverBudget {
        need,
        budget: cfg.budget,
    })
}

/// Panel layout of the transforms of a set of polynomial vectors (rows of `A`, or columns of `B`): vector `x` holds
/// `kk` transforms of length `t`, as `[l / 8][point][l % 8]` (the last group may be narrower).
#[derive(Clone, Copy)]
struct Panel {
    kk: usize,
    t: usize,
}

impl Panel {
    #[inline(always)]
    fn groups(&self) -> usize {
        self.kk.div_ceil(8)
    }
    #[inline(always)]
    fn width(&self, g: usize) -> usize {
        (self.kk - 8 * g).min(8)
    }
    /// Offset of group `g` of vector `x`.
    #[inline(always)]
    fn off(&self, x: usize, g: usize) -> usize {
        x * self.kk * self.t + 8 * g * self.t
    }
}

/// Forward transforms of `nv` vectors into panels: vector `x`, inner index `l`, its input `src(x, l)` (canonical
/// residues mod `p`, lifted to the transform modulus by [`ntt::Modq::red64`]), wrapped cyclically if longer than
/// the transform.
fn forward_panels<'s, E: Copy + Send + Sync + 's, F, S>(
    f: &F,
    pl: &Plan,
    nv: usize,
    kk: usize,
    src: S,
    par: bool,
) -> Vec<u64>
where
    F: PrimeField<Elem = E>,
    S: Fn(usize, usize) -> &'s [E] + Sync + Send,
{
    let t = pl.len;
    let lay = Panel { kk, t };
    let mut buf = vec![0u64; nv * kk * t];
    let mut items: Vec<(usize, usize, &mut [u64])> = Vec::with_capacity(nv * lay.groups());
    let mut rest: &mut [u64] = &mut buf;
    for x in 0..nv {
        for g in 0..lay.groups() {
            let (h, tl) = core::mem::take(&mut rest).split_at_mut(lay.width(g) * t);
            items.push((x, g, h));
            rest = tl;
        }
    }
    let m = pl.m;
    for_each_init(
        par,
        items,
        || vec![0u64; t],
        |v, (x, g, dst)| {
            let wl = lay.width(g);
            for li in 0..wl {
                let s = src(x, 8 * g + li);
                if s.len() <= t {
                    for (d, &e) in v.iter_mut().zip(s) {
                        *d = m.red64(f.to_canonical(e));
                    }
                    v[s.len()..].fill(0);
                } else {
                    v.fill(0);
                    for (kx, &e) in s.iter().enumerate() {
                        let d = &mut v[kx % t];
                        *d = m.add(*d, m.red64(f.to_canonical(e)));
                    }
                }
                pl.forward(v);
                for (tt, &val) in v.iter().enumerate() {
                    dst[tt * wl + li] = val;
                }
            }
        },
    );
    buf
}

/// One tile (`TI x TJ` outputs) of the pointwise products over the points `t0 .. t0 + len`: `out[((i - r0) * wb +
/// j) * rt + s0 + t] = sum_l A_il(t) B_lj(t) mod q` (`out` starts at row `r0`).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn pw_tile<const TI: usize, const TJ: usize>(
    m: &ntt::Modq,
    ta: &[u64],
    tb: &[u64],
    lay: Panel,
    (i0, j0, wb, r0): (usize, usize, usize, usize),
    (t0, len, s0, rt): (usize, usize, usize, usize),
    out: &mut [u64],
) {
    let ng = lay.groups();
    for t in 0..len {
        let pt = t0 + t;
        let mut acc = [[0u128; TJ]; TI];
        let mut cnt = 0;
        for g in 0..ng {
            let wl = lay.width(g);
            if cnt + wl > 16 {
                for row in acc.iter_mut() {
                    for z in row.iter_mut() {
                        *z = m.fold(*z);
                    }
                }
                cnt = 0;
            }
            let a: [&[u64]; TI] = core::array::from_fn(|ii| {
                let o = lay.off(i0 + ii, g) + pt * wl;
                &ta[o..o + wl]
            });
            let b: [&[u64]; TJ] = core::array::from_fn(|jj| {
                let o = lay.off(j0 + jj, g) + pt * wl;
                &tb[o..o + wl]
            });
            for li in 0..wl {
                for ii in 0..TI {
                    let x = a[ii][li] as u128;
                    for jj in 0..TJ {
                        acc[ii][jj] += x * b[jj][li] as u128;
                    }
                }
            }
            cnt += wl;
        }
        for ii in 0..TI {
            for jj in 0..TJ {
                out[((i0 + ii - r0) * wb + j0 + jj) * rt + s0 + t] = m.reduce128(acc[ii][jj]);
            }
        }
    }
}

/// The pointwise products of a block: `r x wb` transforms, stored by ranges of [`PW_TASK`] points: `[range][i * wb
/// + j][point in range]`. A task is a range and a group of rows; it runs 8 points at a time over its 2x2 tiles (the
/// 8 points of every panel group of its rows of `A` and of the block's columns stay in L2).
fn pointwise(
    m: &ntt::Modq,
    ta: &[u64],
    tb: &[u64],
    (r, kk, wb, t): (usize, usize, usize, usize),
    par: bool,
) -> Vec<u64> {
    let lay = Panel { kk, t };
    let e = r * wb;
    let rt = PW_TASK.min(t);
    // rows per task (even): enough tasks for the threads when the transforms are short
    let ranges = t / rt;
    let groups = (4 * threads(par)).div_ceil(ranges).clamp(1, r.div_ceil(2));
    let gr = 2 * r.div_ceil(2 * groups);
    let mut pb = vec![0u64; e * t];
    let mut items: Vec<(usize, usize, &mut [u64])> = Vec::with_capacity(ranges * r.div_ceil(gr));
    for (task, chunk) in pb.chunks_mut(e * rt).enumerate() {
        for (g, sub) in chunk.chunks_mut(gr * wb * rt).enumerate() {
            items.push((task, g * gr, sub));
        }
    }
    for_each_init(
        par,
        items,
        || (),
        |_, (task, r0, out)| {
            let t0 = task * rt;
            let r1 = (r0 + gr).min(r);
            let mut s0 = 0;
            while s0 < rt {
                let len = 8.min(rt - s0);
                let pts = (t0 + s0, len, s0, rt);
                let mut i0 = r0;
                while i0 < r1 {
                    let mut j0 = 0;
                    while j0 < wb {
                        // rows relative to the task's slice of `out`
                        let ij = (i0, j0, wb, r0);
                        match (r1 - i0 >= 2, wb - j0 >= 2) {
                            (true, true) => pw_tile::<2, 2>(m, ta, tb, lay, ij, pts, out),
                            (true, false) => pw_tile::<2, 1>(m, ta, tb, lay, ij, pts, out),
                            (false, true) => pw_tile::<1, 2>(m, ta, tb, lay, ij, pts, out),
                            (false, false) => pw_tile::<1, 1>(m, ta, tb, lay, ij, pts, out),
                        }
                        j0 += 2;
                    }
                    i0 += 2;
                }
                s0 += len;
            }
        },
    );
    pb
}

/// One output row `i` times `TJ` columns of the pointwise products over all points: `out[jj * t + pt]`.
#[inline(always)]
fn pw_row<const TJ: usize>(
    m: &ntt::Modq,
    ta: &[u64],
    tb: &[u64],
    lay: Panel,
    (i, j0): (usize, usize),
    out: &mut [u64],
) {
    let (ng, t) = (lay.groups(), lay.t);
    for pt in 0..t {
        let mut acc = [0u128; TJ];
        let mut cnt = 0;
        for g in 0..ng {
            let wl = lay.width(g);
            if cnt + wl > 16 {
                for z in acc.iter_mut() {
                    *z = m.fold(*z);
                }
                cnt = 0;
            }
            let oa = lay.off(i, g) + pt * wl;
            let a = &ta[oa..oa + wl];
            let b: [&[u64]; TJ] = core::array::from_fn(|jj| {
                let o = lay.off(j0 + jj, g) + pt * wl;
                &tb[o..o + wl]
            });
            for li in 0..wl {
                let x = a[li] as u128;
                for jj in 0..TJ {
                    acc[jj] += x * b[jj][li] as u128;
                }
            }
            cnt += wl;
        }
        for jj in 0..TJ {
            out[jj * t + pt] = m.reduce128(acc[jj]);
        }
    }
}

/// The fused path ([`FUSED_MAX_T`]): pointwise products, inverse transforms and the wanted coefficients into `res`
/// (as [`inverse_into`]), one task per output row and four columns.
#[allow(clippy::too_many_arguments)]
fn pw_inverse_fused(
    pl: &Plan,
    ta: &[u64],
    tb: &[u64],
    (r, kk, wb, t): (usize, usize, usize, usize),
    (lo, n, off, span, fold): (usize, usize, usize, usize, bool),
    res: &mut [u64],
    par: bool,
) {
    let lay = Panel { kk, t };
    let m = pl.m;
    let mut items: Vec<(usize, usize, &mut [u64])> = Vec::with_capacity(r * wb.div_ceil(4));
    let mut rest: &mut [u64] = res;
    for i in 0..r {
        let mut j0 = 0;
        while j0 < wb {
            let tj = 4.min(wb - j0);
            let (h, tl) = core::mem::take(&mut rest).split_at_mut(tj * n);
            items.push((i, j0, h));
            rest = tl;
            j0 += tj;
        }
    }
    for_each_init(
        par,
        items,
        || vec![0u64; 4 * t],
        |v, (i, j0, dst)| {
            let tj = dst.len() / n.max(1);
            match tj {
                4 => pw_row::<4>(&m, ta, tb, lay, (i, j0), v),
                3 => pw_row::<3>(&m, ta, tb, lay, (i, j0), v),
                2 => pw_row::<2>(&m, ta, tb, lay, (i, j0), v),
                _ => pw_row::<1>(&m, ta, tb, lay, (i, j0), v),
            }
            for (jj, d) in dst.chunks_mut(n).enumerate() {
                let w = &mut v[jj * t..(jj + 1) * t];
                pl.inverse_plain(w);
                extract(&m, w, (lo, off, span, fold), d);
            }
        },
    );
}

/// `dst[s] += v[(lo + s - off) mod T]` (`fold`), else for `lo + s - off` in `0 .. span` only.
#[inline]
fn extract(
    m: &ntt::Modq,
    v: &[u64],
    (lo, off, span, fold): (usize, usize, usize, bool),
    dst: &mut [u64],
) {
    let t = v.len();
    for (s, d) in dst.iter_mut().enumerate() {
        let c = lo + s;
        if fold {
            *d = m.add(*d, v[(c - off) % t]);
        } else if c >= off && c - off < span {
            *d = m.add(*d, v[c - off]);
        }
    }
}

/// Inverse transforms of a block's pointwise products, adding the wanted coefficients into `res` (`[i * wb +
/// j][s]`, `n` per entry, mod `q`): coefficient `lo + s` of the result is value `(lo + s - off) mod T` of the
/// cyclic product of a piece placed at degree `off` (`fold`: the transform may fold; else only `0 .. span` is
/// valid).
#[allow(clippy::too_many_arguments)]
fn inverse_into(
    pl: &Plan,
    pb: &[u64],
    (e, t): (usize, usize),
    (lo, n, off, span, fold): (usize, usize, usize, usize, bool),
    res: &mut [u64],
    par: bool,
) {
    let rt = PW_TASK.min(t);
    let m = pl.m;
    let items: Vec<(usize, &mut [u64])> = res.chunks_mut(n).enumerate().collect();
    for_each_init(
        par,
        items,
        || vec![0u64; t],
        |v, (x, dst)| {
            for (task, piece) in v.chunks_mut(rt).enumerate() {
                let o = (task * e + x) * rt;
                piece.copy_from_slice(&pb[o..o + rt]);
            }
            pl.inverse_plain(v);
            extract(&m, v, (lo, off, span, fold), dst);
        },
    );
}

/// Coefficients `lo .. hi` of `A B` by the NTT (three primes and CRT, two for small `p`, or directly mod `p`), in
/// column blocks (module documentation).
#[allow(clippy::too_many_arguments)]
pub(crate) fn mul_range_ntt<F: PrimeField>(
    f: &F,
    a: PRef<'_, F::Elem>,
    b: PRef<'_, F::Elem>,
    lo: usize,
    hi: usize,
    low_zero: bool,
    held: usize,
    cfg: &MulCfg,
) -> Result<Prod<F::Elem>, OverBudget> {
    let (r, kk, c) = (a.rows, a.cols, b.cols);
    let n = hi.saturating_sub(lo);
    let es = core::mem::size_of::<F::Elem>();
    let out_bytes = r * c * n * es;
    let zero = |cfg: &MulCfg| -> Result<Prod<F::Elem>, OverBudget> {
        check_budget(held + out_bytes, cfg)?;
        Ok(Prod {
            m: PMat::zeros(r, c, n, f.zero()),
            alias: None,
        })
    };
    if a.len == 0 || b.len == 0 || n == 0 || kk == 0 {
        return zero(cfg);
    }
    let full = a.len + b.len - 1;
    // coefficients from `full` on are zero
    let hi_eff = hi.min(full);
    if hi_eff <= lo {
        return zero(cfg);
    }
    let Some(sh) = ntt_shape(
        f.modulus(),
        (r, kk, c),
        (a.len, b.len),
        lo,
        hi_eff,
        low_zero,
        held,
        out_bytes,
        cfg,
    )?
    else {
        // never for p < 2^63 at the sizes the crate supports; fall back to the exact Karatsuba path
        check_budget(held + out_bytes, cfg)?;
        let kc = MulCfg {
            kara_from: KARA_FROM,
            ntt_from: usize::MAX,
            ..*cfg
        };
        return Ok(Prod {
            m: mul_range_poly(f, a, b, lo, hi, true, &kc),
            alias: None,
        });
    };
    trace_mark!(
        sh.peak,
        "ntt {r}x{kk}x{c} T={} n={n} k={} np={} w={} outer={} model_gb={:.3}",
        sh.t,
        sh.k,
        sh.np,
        sh.w,
        sh.block_outer,
        sh.peak as f64 / 1e9
    );
    let t = sh.t;
    let ne = hi_eff - lo;
    let par = cfg.par && r * kk * c * t >= PAR_MIN_WORK;
    let plans: Vec<Plan> = match sh.direct {
        Some(w) => vec![Plan::new(f.modulus(), w, t)],
        None => (0..sh.k).map(|i| Plan::for_prime(i, t)).collect(),
    };
    let crt = CrtField::new(f, sh.k.max(2));
    let mut out = PMat::zeros(r, c, n, f.zero());
    // pieces of B: (degree offset, coefficient range of B)
    let pieces: Vec<(usize, usize, usize)> = (0..sh.np)
        .map(|j| (j * sh.h, j * sh.h, ((j + 1) * sh.h).min(b.len)))
        .filter(|&(off, b0, b1)| b0 < b1 && off < hi_eff && off + a.len + (b1 - b0) - 1 > lo)
        .collect();
    let fold = sh.np == 1;
    let blocks: Vec<(usize, usize)> = (0..c.div_ceil(sh.w))
        .map(|q| (q * sh.w, (sh.w).min(c - q * sh.w)))
        .collect();
    // the residues of one prime for a block, into `res` (`[i * wb + jj][s]`)
    let block_residues = |pl: &Plan, ta: &[u64], j0: usize, wb: usize, res: &mut [u64]| {
        for &(off, b0, b1) in &pieces {
            let tb = timed!(
                4,
                forward_panels(f, pl, wb, kk, |jj, l| &b.entry(l, j0 + jj)[b0..b1], par)
            );
            let span = a.len + (b1 - b0) - 1;
            if t <= FUSED_MAX_T {
                timed!(
                    5,
                    pw_inverse_fused(
                        pl,
                        ta,
                        &tb,
                        (r, kk, wb, t),
                        (lo, ne, off, span, fold),
                        res,
                        par
                    )
                );
                continue;
            }
            let pb = timed!(5, pointwise(&pl.m, ta, &tb, (r, kk, wb, t), par));
            drop(tb);
            timed!(
                6,
                inverse_into(pl, &pb, (r * wb, t), (lo, ne, off, span, fold), res, par)
            );
        }
    };
    // CRT (or the direct residues) of a block into `out`; `res[q]` = residues of prime q
    let emit = |out: &mut PMat<F::Elem>, j0: usize, wb: usize, res: [&[u64]; 3]| {
        let items: Vec<(usize, &mut [F::Elem])> = out.data.chunks_mut(c * n).enumerate().collect();
        for_each_init(
            par,
            items,
            || (),
            |_, (i, row)| {
                for jj in 0..wb {
                    let dst = &mut row[(j0 + jj) * n..(j0 + jj) * n + ne];
                    let o = (i * wb + jj) * ne;
                    for (s, d) in dst.iter_mut().enumerate() {
                        *d = if sh.k == 1 {
                            f.from_u64(res[0][o + s])
                        } else {
                            let z = |q: usize| if q < sh.k { res[q][o + s] } else { 0 };
                            crt.reconstruct(f, [z(0), z(1), z(2)])
                        };
                    }
                }
            },
        );
    };
    let ta_of = |pl: &Plan| forward_panels(f, pl, r, kk, |i, l| a.entry(i, l), par);
    if sh.block_outer {
        let ta: Vec<Vec<u64>> = timed!(3, plans.iter().map(ta_of).collect());
        let mut res: Vec<Vec<u64>> = vec![Vec::new(); sh.k];
        for &(j0, wb) in &blocks {
            for (q, pl) in plans.iter().enumerate() {
                res[q].clear();
                res[q].resize(r * wb * ne, 0);
                block_residues(pl, &ta[q], j0, wb, &mut res[q]);
            }
            let z: &[u64] = &[];
            let rr = [0, 1, 2].map(|q| res.get(q).map_or(z, |v| &v[..]));
            timed!(7, emit(&mut out, j0, wb, rr));
        }
    } else {
        // residues of the earlier primes for all of C, block-major (block at r * ne * j0)
        let mut store: Vec<Vec<u64>> = (0..sh.k - 1).map(|_| vec![0u64; r * c * ne]).collect();
        let mut cur: Vec<u64> = Vec::new();
        for (q, pl) in plans.iter().enumerate() {
            let ta = timed!(3, ta_of(pl));
            for &(j0, wb) in &blocks {
                let o = r * ne * j0;
                let len = r * wb * ne;
                if q + 1 < sh.k {
                    block_residues(pl, &ta, j0, wb, &mut store[q][o..o + len]);
                } else {
                    cur.clear();
                    cur.resize(len, 0);
                    block_residues(pl, &ta, j0, wb, &mut cur);
                    let z: &[u64] = &[];
                    let s0 = store.first().map_or(z, |v| &v[o..o + len]);
                    let s1 = store.get(1).map_or(z, |v| &v[o..o + len]);
                    let rr = match sh.k {
                        1 => [&cur[..], z, z],
                        2 => [s0, &cur[..], z],
                        _ => [s0, s1, &cur[..]],
                    };
                    timed!(7, emit(&mut out, j0, wb, rr));
                }
            }
            trace_mark!(sh.peak, "ntt prime {q} done");
        }
    }
    Ok(Prod {
        m: out,
        alias: (low_zero && fold).then_some(t),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::field::{Barrett31, Mersenne61, Mont64};

    fn rnd(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn random<F: PrimeField>(f: &F, r: usize, c: usize, len: usize, seed: u64) -> PMat<F::Elem> {
        let mut s = seed | 1;
        let mut m = PMat::zeros(r, c, len, f.zero());
        for x in m.data.iter_mut() {
            *x = f.from_u64(rnd(&mut s));
        }
        m
    }

    fn all_max<F: PrimeField>(f: &F, r: usize, c: usize, len: usize) -> PMat<F::Elem> {
        let mut m = PMat::zeros(r, c, len, f.zero());
        let v = f.from_u64(f.modulus() - 1);
        m.data.fill(v);
        m
    }

    fn school() -> MulCfg {
        MulCfg {
            kara_from: usize::MAX,
            ntt_from: usize::MAX,
            ..MulCfg::new(0, false)
        }
    }

    fn mul<F: PrimeField>(
        f: &F,
        a: &PMat<F::Elem>,
        b: &PMat<F::Elem>,
        lo: usize,
        hi: usize,
        cfg: &MulCfg,
    ) -> PMat<F::Elem> {
        mul_range(f, a.view(), b.view(), lo, hi, false, 0, cfg)
            .unwrap()
            .m
    }

    fn check<F: PrimeField>(f: &F, a: &PMat<F::Elem>, b: &PMat<F::Elem>) {
        let full = a.len + b.len - 1;
        let want = mul(f, a, b, 0, full, &school());
        let short = a.len.min(b.len);
        let mut cfgs = Vec::new();
        for (kf, nf) in [
            (2, usize::MAX),
            (short, usize::MAX),
            (short + 1, usize::MAX),
            (usize::MAX, short),
            (2, 1),
        ] {
            for par in [false, true] {
                cfgs.push(MulCfg {
                    kara_from: kf,
                    ntt_from: nf,
                    ..MulCfg::new(0, par)
                });
            }
        }
        // NTT column blocks of 1, 2, 3 (not dividing most widths) and b.cols, and forced pieces of B
        for block in [1, 2, 3, b.cols] {
            for pieces in [0, 1, 2, 3] {
                cfgs.push(MulCfg {
                    ntt_from: 1,
                    block,
                    pieces,
                    ..MulCfg::new(0, block % 2 == 0)
                });
            }
        }
        for cfg in &cfgs {
            assert_eq!(mul(f, a, b, 0, full, cfg), want, "{cfg:?}");
            // a middle range, and a range reaching past the product
            let lo = full / 3;
            let hi = (2 * full / 3).max(lo + 1);
            assert_eq!(
                mul(f, a, b, lo, hi, cfg),
                want.slice(lo, hi, f.zero()),
                "middle {cfg:?}"
            );
            assert_eq!(
                mul(f, a, b, lo, full + 3, cfg),
                want.slice(lo, full + 3, f.zero()),
                "past the end {cfg:?}"
            );
        }
    }

    #[test]
    fn products_agree_with_schoolbook() {
        let b31 = Barrett31::new(2_147_483_647).unwrap();
        let b3 = Barrett31::new(3).unwrap();
        let m61 = Mersenne61;
        let mn = Mont64::new((1u64 << 62) - 57).unwrap();
        let mbig = Mont64::new(9_223_372_036_854_775_783).unwrap();
        let friendly = Barrett31::new(998_244_353).unwrap();
        let mut seed = 7u64;
        for &(r, k, c) in &[(1, 1, 1), (2, 3, 2), (3, 5, 4), (2, 9, 5)] {
            for &(la, lb) in &[
                (1, 1),
                (2, 3),
                (7, 7),
                (31, 32),
                (32, 33),
                (33, 17),
                (64, 65),
                (100, 40),
                (65, 64),
            ] {
                seed += 1;
                check(
                    &b31,
                    &random(&b31, r, k, la, seed),
                    &random(&b31, k, c, lb, seed + 9),
                );
                check(
                    &b3,
                    &random(&b3, r, k, la, seed),
                    &random(&b3, k, c, lb, seed + 9),
                );
                check(
                    &m61,
                    &random(&m61, r, k, la, seed),
                    &random(&m61, k, c, lb, seed + 9),
                );
                check(
                    &mn,
                    &random(&mn, r, k, la, seed),
                    &random(&mn, k, c, lb, seed + 9),
                );
                check(
                    &mbig,
                    &random(&mbig, r, k, la, seed),
                    &random(&mbig, k, c, lb, seed + 9),
                );
                check(
                    &friendly,
                    &random(&friendly, r, k, la, seed),
                    &random(&friendly, k, c, lb, seed + 9),
                );
            }
        }
        // the CRT bound: all entries p - 1 at the largest inner dimension in use (2b = 128)
        let a = all_max(&mbig, 1, 128, 300);
        let b = all_max(&mbig, 128, 1, 300);
        check(&mbig, &a, &b);
        let a = all_max(&m61, 1, 128, 257);
        let b = all_max(&m61, 128, 1, 256);
        check(&m61, &a, &b);
    }

    /// Lengths at the threshold boundaries and odd degrees, square shapes of the recursion (`n x n` by `n x n` and
    /// `b x n` by `n x n`), every path and block width against schoolbook.
    #[test]
    fn products_at_threshold_boundaries() {
        let f = Mersenne61;
        let mut seed = 101u64;
        for &(r, k, c) in &[(4, 8, 8), (8, 8, 8)] {
            let nf = ntt_from_default(k);
            for la in [nf - 1, nf, nf + 1, KARA_FROM - 1, KARA_FROM, 2 * nf + 1] {
                for lb in [la / 4 + 1, la, la + 1] {
                    seed += 2;
                    let a = random(&f, r, k, la, seed);
                    let b = random(&f, k, c, lb, seed + 1);
                    let full = la + lb - 1;
                    let want = mul(&f, &a, &b, 0, full, &school());
                    for block in [0, 1, 3, c] {
                        let cfg = MulCfg {
                            block,
                            ..MulCfg::new(0, true)
                        };
                        assert_eq!(mul(&f, &a, &b, 0, full, &cfg), want, "la {la} lb {lb}");
                    }
                }
            }
        }
    }

    /// The `low_zero` contract: coefficient `c` of the result is the exact coefficient `c` plus, for `c >= T`, the
    /// exact coefficient `c - T`, for random inputs (whose low part does not vanish).
    #[test]
    fn low_zero_folds_only_onto_low_coefficients() {
        let f = Mersenne61;
        let mut seed = 5u64;
        for &(la, lb) in &[(40, 11), (64, 17), (100, 26), (33, 9)] {
            seed += 3;
            let a = random(&f, 2, 3, la, seed);
            let b = random(&f, 3, 4, lb, seed + 1);
            let full = la + lb - 1;
            let want = mul(&f, &a, &b, 0, full, &school());
            let (lo, hi) = (la / 2, la);
            for block in [0, 1, 3] {
                let cfg = MulCfg {
                    ntt_from: 1,
                    block,
                    ..MulCfg::new(0, false)
                };
                let p = mul_range(&f, a.view(), b.view(), lo, hi, true, 0, &cfg).unwrap();
                let t = p.alias.unwrap();
                assert!(t >= hi - lo && t >= full - lo);
                for i in 0..2 {
                    for j in 0..4 {
                        for s in 0..hi - lo {
                            let c = lo + s;
                            let mut v = want.entry(i, j)[c];
                            if c >= t {
                                assert!(c - t < lo);
                                v = f.add(v, want.entry(i, j)[c - t]);
                            }
                            assert_eq!(p.m.entry(i, j)[s], v, "la {la} lb {lb} c {c}");
                        }
                    }
                }
            }
        }
    }

    /// The budget: a product that fits only in narrow blocks gets them, and one that cannot fit is refused.
    #[test]
    fn budget_narrows_blocks_or_refuses() {
        let f = Mersenne61;
        let (r, k, c, len) = (4, 8, 8, 600);
        let a = random(&f, r, k, len, 3);
        let b = random(&f, k, c, len, 4);
        let full = 2 * len - 1;
        let want = mul(&f, &a, &b, 0, full, &school());
        let base = MulCfg {
            ntt_from: 1,
            ..MulCfg::new(0, false)
        };
        let out = r * c * full * 8;
        let held = a.bytes() + b.bytes();
        let sh = |budget: usize| {
            ntt_shape(
                f.modulus(),
                (r, k, c),
                (len, len),
                0,
                full,
                false,
                held,
                out,
                &base.with_budget(budget),
            )
        };
        let wide = sh(usize::MAX).unwrap().unwrap();
        assert!(wide.w >= 1);
        // the narrowest block of the cheapest shape
        let (fixed, col) = ntt_mem(r, k, c, full, wide.t, wide.k, wide.block_outer, 1);
        let tight = held + out + fixed + col;
        let narrow = sh(tight).unwrap().unwrap();
        assert!(narrow.w >= 1 && narrow.peak <= tight, "{narrow:?}");
        let cfg = base.with_budget(tight);
        let got = mul_range(&f, a.view(), b.view(), 0, full, false, held, &cfg).unwrap();
        assert_eq!(got.m, want);
        // below every shape's minimum: refused, with the need reported
        let e = sh(held + out).unwrap_err();
        assert!(e.need > held + out && e.budget == held + out);
        assert!(
            mul_range(
                &f,
                a.view(),
                b.view(),
                0,
                full,
                false,
                held,
                &base.with_budget(held + out)
            )
            .is_err()
        );
        // the polynomial paths refuse a budget below their output
        let small = MulCfg {
            budget: out - 1,
            ..school()
        };
        assert!(mul_range(&f, a.view(), b.view(), 0, full, false, 0, &small).is_err());
    }

    #[test]
    fn trim_and_slice() {
        let f = Barrett31::new(7).unwrap();
        let mut m = PMat::zeros(2, 2, 5, f.zero());
        m.entry_mut(1, 0)[2] = f.one();
        m.entry_mut(0, 1)[1] = f.one();
        let want = m.slice(0, 3, f.zero());
        m.trim(f.zero());
        assert_eq!(m.len, 3);
        assert_eq!(m, want);
        assert_eq!(m.entry(1, 0), &[0, 0, 1]);
        let z = PMat::zeros(1, 1, 4, f.zero());
        let mut z2 = z.clone();
        z2.trim(f.zero());
        assert_eq!(z2.len, 1);
    }

    #[test]
    fn views() {
        let f = Barrett31::new(101).unwrap();
        let m = random(&f, 3, 4, 6, 9);
        let v = m.view().row_range(1, 3).prefix(4);
        assert_eq!((v.rows, v.cols, v.len), (2, 4, 4));
        assert_eq!(v.entry(1, 2), &m.entry(2, 2)[..4]);
        assert_eq!(v.bytes(), 2 * 4 * 4 * 4);
    }
}
