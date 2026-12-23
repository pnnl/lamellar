//! [`RankOperator`]: the preconditioned square operator of the rank route, serial or distributed, and the
//! generalised butterfly network of CEKSTV 2002 Thm 6.2.
//!
//! # The network (CEKSTV 2002 §6.1, eq. (4)-(6); convention of THEOREMS (e))
//!
//! Write `m = n_1 + ... + n_p`, `n_k = 2^{l_k}`, `l_1 < ... < l_p` (the binary digits of `m`). Block `k` occupies
//! `[S_{k-1}, S_k)` (smallest first). The network applies, in order:
//!
//! 1. levels `j = 1 ..= l_p`: in every block with `l_k >= j`, the switch on the pair `(S_{k-1} + i,
//!    S_{k-1} + i + 2^{j-1})` for each `i` with bit `j-1` clear (the power-of-two butterflies; disjoint blocks, so
//!    their order does not matter);
//! 2. joins `k = 2 ..= p`: the switch on `(j, n_k + j)` for `j in 0..S_{k-1}` ("`Σ_{i<k} n_i` merged with the far
//!    right nodes of `n_k`").
//!
//! A switch on `(x, y)` (x the lower index) is `E(a)(x, y) = (x + a y, y + (x + a y))`, determinant 1, with its own
//! `a` uniform from `F_p \ {0}`, drawn by the sampler from (stage, lower index): the network does not depend on the
//! layout. The switch count is eq. (5), `Σ_k (n_k/2) l_k + Σ_{k<p} S_k <= (m/2) ceil(log2 m)` ([`butterfly_switch_count`]).
//! `Bf^T` applies the stages in reverse order with the transposed switch `(x, y) -> (x + y, a (x + y) + y)`.
//!
//! Distributed: every stage pairs a contiguous range with a translate of it, so the partners of a PE's range are a
//! few contiguous runs. A stage whose pairs cross a PE boundary is one publish / get / release round (scheme S1 of
//! the butterfly cost study, on the SpMV layout, no AMs); other stages are local.

use super::{DistOperator, ModpOperator, Preconditioner, STREAM_BF, STREAM_D1, STREAM_D2};
use crate::modp::field::{PrimeField, Sampler};
use crate::modp::spmm::{ModpValue, SpmmModp};
use crate::sparse::{CsrMatrix, SparseError};
use std::fmt;
use std::ops::Range;

/// Errors of [`RankOperator`]'s products.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperatorError {
    /// A local product failed.
    Sparse(SparseError),
    /// A distributed product or exchange failed.
    #[cfg(feature = "lamellar")]
    Dist(crate::dist::DistError),
    /// A block of the wrong size (the collectives were still completed).
    Shape {
        /// the argument (`"x block"`, `"y block"`)
        what: &'static str,
        /// expected length
        expected: u64,
        /// given length
        got: u64,
    },
    /// An internal invariant failed (a bug; reported instead of a panic).
    Internal(&'static str),
}

impl fmt::Display for OperatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OperatorError::Sparse(e) => write!(f, "{e}"),
            #[cfg(feature = "lamellar")]
            OperatorError::Dist(e) => write!(f, "{e}"),
            OperatorError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: length {got}, expected {expected}"),
            OperatorError::Internal(s) => write!(f, "internal error: {s}"),
        }
    }
}

impl std::error::Error for OperatorError {}

impl From<SparseError> for OperatorError {
    fn from(e: SparseError) -> Self {
        OperatorError::Sparse(e)
    }
}

#[cfg(feature = "lamellar")]
impl From<crate::dist::DistError> for OperatorError {
    fn from(e: crate::dist::DistError) -> Self {
        OperatorError::Dist(e)
    }
}

/// The power-of-two blocks `(offset, log2 size)` of `m`, smallest first.
pub(crate) fn blocks(m: u64) -> Vec<(u64, u32)> {
    let mut out = Vec::new();
    let mut off = 0u64;
    for l in 0..64u32 {
        if m >> l & 1 == 1 {
            out.push((off, l));
            off += 1u64 << l;
        }
    }
    out
}

/// One stage of the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// level `j >= 1` of every block with `l_k >= j` (stride `2^{j-1}`)
    Level(u32),
    /// join of the blocks `1..k` (0-based: blocks[..k]) with block `k`
    Join(usize),
}

pub(crate) fn stages(m: u64) -> Vec<Stage> {
    let b = blocks(m);
    let top = b.last().map_or(0, |x| x.1);
    let mut s: Vec<Stage> = (1..=top).map(Stage::Level).collect();
    s.extend((1..b.len()).map(Stage::Join));
    s
}

fn stage_id(s: Stage) -> u64 {
    match s {
        Stage::Level(j) => j as u64,
        Stage::Join(k) => (1 << 32) + k as u64,
    }
}

/// The partner of global index `g` in stage `s` (`None` if `g` is not switched in it), and whether `g` is the lower
/// index of its pair.
pub(crate) fn partner(m: u64, bl: &[(u64, u32)], s: Stage, g: u64) -> Option<(u64, bool)> {
    match s {
        Stage::Level(j) => {
            let k = bl.iter().rposition(|&(o, _)| o <= g)?;
            let (o, l) = bl[k];
            if l < j || g >= m {
                return None;
            }
            let h = 1u64 << (j - 1);
            let i = g - o;
            Some((o + (i ^ h), i & h == 0))
        }
        Stage::Join(k) => {
            let (ok, lk) = bl[k];
            let nk = 1u64 << lk;
            if g < ok {
                Some((g + nk, true))
            } else if g >= nk && g < nk + ok {
                Some((g - nk, false))
            } else {
                None
            }
        }
    }
}

/// The number of switches of the generalised network on `m` (eq. (5)).
pub fn butterfly_switch_count(m: u64) -> u64 {
    let bl = blocks(m);
    let level: u64 = bl.iter().map(|&(_, l)| (1u64 << l) / 2 * l as u64).sum();
    let join: u64 = bl.iter().skip(1).map(|&(o, _)| o).sum();
    level + join
}

/// Does stage `s` pair indices on different PEs of the partition `offsets`? Conservative: `false` only if no pair
/// crosses.
#[cfg_attr(not(any(test, feature = "lamellar")), allow(dead_code))]
pub(crate) fn stage_crosses(m: u64, bl: &[(u64, u32)], s: Stage, offsets: &[u64]) -> bool {
    let inner = offsets.iter().copied().filter(|&b| b > 0 && b < m);
    match s {
        Stage::Level(j) => {
            let h2 = 1u64 << j;
            inner.into_iter().any(|b| {
                bl.iter().any(|&(o, l)| {
                    l >= j && b > o && b < o + (1u64 << l) && !(b - o).is_multiple_of(h2)
                })
            })
        }
        Stage::Join(k) => {
            let (ok, lk) = bl[k];
            let sk = ok + (1u64 << lk);
            inner.into_iter().any(|b| b < sk)
        }
    }
}

/// The runs of remote partners of `range` in stage `s`: `(start, len)`, sorted, merged.
#[cfg_attr(not(any(test, feature = "lamellar")), allow(dead_code))]
pub(crate) fn remote_partner_runs(
    m: u64,
    bl: &[(u64, u32)],
    s: Stage,
    range: Range<u64>,
) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut push = |a: u64, b: u64| {
        // remove the local part [range)
        let mut add = |x: u64, y: u64| {
            if x < y {
                runs.push((x, y));
            }
        };
        add(a, b.min(range.start).max(a));
        add(a.max(range.end).min(b), b);
    };
    match s {
        Stage::Level(j) => {
            let h = 1u64 << (j - 1);
            for &(o, l) in bl {
                if l < j {
                    continue;
                }
                let (bs, be) = (o, o + (1u64 << l));
                let (a, b) = (range.start.max(bs), range.end.min(be));
                if a >= b {
                    continue;
                }
                // half-segments of length h, relative to o
                let mut g = a;
                while g < b {
                    let seg = (g - o) / h;
                    let seg_end = (o + (seg + 1) * h).min(b);
                    let delta_up = seg.is_multiple_of(2);
                    let (pa, pb) = if delta_up {
                        (g + h, seg_end + h)
                    } else {
                        (g - h, seg_end - h)
                    };
                    // skip quickly over half-segments whose partners are local
                    if !(pa >= range.start && pb <= range.end) {
                        push(pa, pb);
                    }
                    g = seg_end;
                }
            }
        }
        Stage::Join(k) => {
            let (ok, lk) = bl[k];
            let nk = 1u64 << lk;
            // lower side [0, ok) with partners [nk, nk + ok)
            let (a, b) = (range.start.min(ok), range.end.min(ok));
            if a < b {
                push(a + nk, b + nk);
            }
            let (a, b) = (range.start.max(nk), range.end.min(nk + ok));
            if a < b {
                push(a - nk, b - nk);
            }
        }
    }
    let _ = m;
    runs.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (a, b) in runs {
        match out.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out.into_iter().map(|(a, b)| (a, b - a)).collect()
}

/// Apply one stage: `x` holds the rows `range` (w lanes each); `remote` the fetched partner runs `(start, len, data)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_local<F: PrimeField>(
    f: &F,
    smp: &Sampler,
    m: u64,
    bl: &[(u64, u32)],
    s: Stage,
    transpose: bool,
    range: Range<u64>,
    w: usize,
    x: &[F::Elem],
    remote: &[(u64, u64, Vec<F::Elem>)],
    out: &mut [F::Elem],
) -> Result<(), &'static str> {
    let row = |g: u64| -> Option<&[F::Elem]> {
        if g >= range.start && g < range.end {
            let i = (g - range.start) as usize * w;
            return x.get(i..i + w);
        }
        let k = remote.partition_point(|r| r.0 <= g).checked_sub(1)?;
        let (st, len, d) = &remote[k];
        if g >= st + len {
            return None;
        }
        let i = (g - st) as usize * w;
        d.get(i..i + w)
    };
    out.copy_from_slice(x);
    let id = stage_id(s);
    for g in range.clone() {
        let Some((q, lower)) = partner(m, bl, s, g) else {
            continue;
        };
        let (lo, hi) = if lower { (g, q) } else { (q, g) };
        let a = smp.nonzero_elem(f, STREAM_BF, id, lo);
        let xr = row(lo).ok_or("butterfly partner row missing")?;
        let yr = row(hi).ok_or("butterfly partner row missing")?;
        let o = (g - range.start) as usize * w;
        let dst = &mut out[o..o + w];
        for k in 0..w {
            let (xv, yv) = (xr[k], yr[k]);
            dst[k] = if !transpose {
                // (x, y) -> (x + a y, y + x + a y)
                let t = f.add(xv, f.mul(a, yv));
                if lower { t } else { f.add(yv, t) }
            } else {
                // (x, y) -> (x + y, a (x + y) + y)
                let t = f.add(xv, yv);
                if lower { t } else { f.add(f.mul(a, t), yv) }
            };
        }
    }
    Ok(())
}

/// The local computation of the whole network (serial, or one PE holding every row).
#[cfg(test)]
pub(crate) fn network_serial<F: PrimeField>(
    f: &F,
    smp: &Sampler,
    m: u64,
    w: usize,
    transpose: bool,
    x: &mut Vec<F::Elem>,
) -> Result<(), &'static str> {
    let bl = blocks(m);
    let mut st = stages(m);
    if transpose {
        st.reverse();
    }
    let mut out = vec![f.zero(); x.len()];
    for s in st {
        stage_local(f, smp, m, &bl, s, transpose, 0..m, w, x, &[], &mut out)?;
        std::mem::swap(x, &mut out);
    }
    Ok(())
}

/// Scale row `i` (global `lo + i`) of a width-`w` block by the diagonal entry `d[i]`.
pub(crate) fn scale_rows<F: PrimeField>(f: &F, d: &[F::Elem], w: usize, x: &mut [F::Elem]) {
    for (i, row) in x.chunks_mut(w.max(1)).enumerate() {
        let di = d[i];
        for v in row.iter_mut() {
            *v = f.mul(*v, di);
        }
    }
}

/// The local products of a [`RankOperator`]: `t = A^T v` / `t = A v` from the operator side to the other side, and
/// back. The distributed backend lives in `crate::modp::dist`.
pub(crate) trait Products<F: PrimeField> {
    /// rows of the operator side on this PE
    fn op_range(&self) -> Range<u64>;
    /// rows of the other side on this PE
    fn other_range(&self) -> Range<u64>;
    /// global sizes (operator side, other side)
    fn sizes(&self) -> (u64, u64);
    /// This PE's part of the matrix identity of `A` (`cert::partial_id` of its rows), `A`'s shape, and whether the
    /// operator is on the rows.
    fn id_part(&self, f: &F) -> IdPart;
    /// operator side -> other side (`A^T` if the operator is on the rows), then row `i` of `t` times `d[i]`
    fn out(
        &mut self,
        f: &F,
        w: usize,
        v: &[F::Elem],
        t: &mut [F::Elem],
        d: &[F::Elem],
    ) -> Result<(), OperatorError>;
    /// other side -> operator side
    fn back(
        &mut self,
        f: &F,
        w: usize,
        t: &[F::Elem],
        y: &mut [F::Elem],
    ) -> Result<(), OperatorError>;
    /// **Collective** if distributed: one stage of the butterfly; `remote` gets the partner runs. The default is the
    /// local stage (one PE holds every row).
    #[allow(clippy::too_many_arguments)]
    fn stage(
        &mut self,
        f: &F,
        smp: &Sampler,
        bl: &[(u64, u32)],
        s: Stage,
        transpose: bool,
        w: usize,
        x: &[F::Elem],
        out: &mut [F::Elem],
    ) -> Result<(), OperatorError> {
        let m = self.sizes().0;
        stage_local(f, smp, m, bl, s, transpose, self.op_range(), w, x, &[], out)
            .map_err(OperatorError::Internal)
    }
}

/// `(sum of row hashes, nnz, nrows, ncols, on_rows)`.
pub(crate) type IdPart = ([u8; 32], u64, u64, u64, bool);

struct SerialProducts<V> {
    a: CsrMatrix<V>,
    on_rows: bool,
    par: bool,
}

impl<F: PrimeField, V: ModpValue<F>> Products<F> for SerialProducts<V> {
    fn op_range(&self) -> Range<u64> {
        0..self.sizes().0
    }
    fn other_range(&self) -> Range<u64> {
        0..self.sizes().1
    }
    fn sizes(&self) -> (u64, u64) {
        let (m, n) = (self.a.nrows as u64, self.a.ncols as u64);
        if self.on_rows { (m, n) } else { (n, m) }
    }
    fn id_part(&self, f: &F) -> IdPart {
        let a = &self.a;
        let (h, nnz) = crate::modp::cert::partial_id((0..a.nrows).map(|i| {
            let (c, v) = a.row(i);
            let e: Vec<(u64, i64)> = c
                .iter()
                .zip(v)
                .map(|(&c, &v)| (c as u64, V::int_value(f, v)))
                .collect();
            (i as u64, e)
        }));
        (h, nnz, a.nrows as u64, a.ncols as u64, self.on_rows)
    }
    fn out(
        &mut self,
        f: &F,
        w: usize,
        v: &[F::Elem],
        t: &mut [F::Elem],
        d: &[F::Elem],
    ) -> Result<(), OperatorError> {
        if self.on_rows {
            self.a.spmm_t(f, w, v, t, self.par)?
        } else {
            self.a.spmm(f, w, v, t, self.par)?
        }
        scale_rows(f, d, w, t);
        Ok(())
    }
    fn back(
        &mut self,
        f: &F,
        w: usize,
        t: &[F::Elem],
        y: &mut [F::Elem],
    ) -> Result<(), OperatorError> {
        if self.on_rows {
            self.a.spmm(f, w, t, y, self.par)?
        } else {
            self.a.spmm_t(f, w, t, y, self.par)?
        }
        Ok(())
    }
}

/// The options of [`RankOperator`], taken by value by [`RankOperator::serial`] and `RankOperator::new`.
///
/// Defaults: `Diagonal`, `precond_seed = 0`, `width = 0`, `par = false`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use]
pub struct RankOperatorOpts {
    /// The preconditioner (default [`Preconditioner::Diagonal`]).
    pub precond: Preconditioner,
    /// The seed of the preconditioner's random parameters (streams `D1`, `D2`, `BF`); part of the operator
    /// identity. Independent of the projection seed of [`WiedemannOpts`](super::WiedemannOpts).
    pub precond_seed: u64,
    /// The native block width, a performance choice: [`apply_block`](ModpOperator::apply_block) accepts any `b`, in
    /// chunks of `width` columns. `0` = any width natively (serial), or the product's width (distributed: any other
    /// value than 0 or the `DistSpmv` block is `InvalidOpts`).
    pub width: usize,
    /// Rayon in the serial products (results identical; ignored by the distributed backend, whose
    /// `SpmvOpts` has its own `par`). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
}

impl Default for RankOperatorOpts {
    fn default() -> Self {
        Self {
            precond: Preconditioner::Diagonal,
            precond_seed: 0,
            width: 0,
            par: false,
        }
    }
}

impl RankOperatorOpts {
    /// Set the preconditioner.
    pub fn with_precond(mut self, precond: Preconditioner) -> Self {
        self.precond = precond;
        self
    }
    /// Set the preconditioner seed.
    pub fn with_precond_seed(mut self, seed: u64) -> Self {
        self.precond_seed = seed;
        self
    }
    /// Set the native block width (`0` = any).
    pub fn with_width(mut self, width: usize) -> Self {
        self.width = width;
        self
    }
    /// Set rayon in the serial products.
    pub fn with_par(mut self, par: bool) -> Self {
        self.par = par;
        self
    }
}

/// The preconditioned square operator whose generator gives `rank(A)` (design §5.2), serial ([`RankOperator::serial`])
/// or over a distributed product (`RankOperator::new`, feature `lamellar`). For an `m x n` matrix with `m <= n` the
/// operator has size `m` (else the roles of `A` and `A^T` swap; no padding):
///
/// ```text
/// Diagonal (default):  B = D1 A D2 A^T
/// Butterfly (option):  B = D1 Bf A D2 A^T Bf^T
/// ```
///
/// Every random parameter is drawn by the seeded sampler from its global index (streams `D1`, `D2`, `BF`), so `B`
/// does not depend on the layout or the PE count.
pub struct RankOperator<F: PrimeField> {
    f: F,
    precond: Preconditioner,
    smp: Sampler,
    m: u64,
    range: Range<u64>,
    /// the native block width (`0`: any width natively)
    width: usize,
    d1: Vec<F::Elem>,
    d2: Vec<F::Elem>,
    prod: Box<dyn Products<F>>,
    seed: u64,
    t_butterfly: f64,
    /// workspaces kept across products (empty until first used): the other-side block `t`, and the operator-side
    /// blocks `v` and `yy` (one chunk of a block wider than the native width)
    ws_t: Vec<F::Elem>,
    ws_v: Vec<F::Elem>,
    ws_y: Vec<F::Elem>,
    /// the butterfly's operator-side block (input, then output)
    ws_b: Vec<F::Elem>,
}

impl<F: PrimeField> RankOperator<F> {
    pub(crate) fn from_products(
        f: F,
        prod: Box<dyn Products<F>>,
        precond: Preconditioner,
        seed: u64,
        width: usize,
    ) -> Self {
        let smp = Sampler::new(seed);
        let d1 = prod
            .op_range()
            .map(|i| smp.nonzero_elem(&f, STREAM_D1, i, 0))
            .collect();
        let d2 = prod
            .other_range()
            .map(|i| smp.nonzero_elem(&f, STREAM_D2, i, 0))
            .collect();
        Self {
            f,
            precond,
            smp,
            m: prod.sizes().0,
            range: prod.op_range(),
            width,
            d1,
            d2,
            prod,
            seed,
            t_butterfly: 0.0,
            ws_t: Vec::new(),
            ws_v: Vec::new(),
            ws_y: Vec::new(),
            ws_b: Vec::new(),
        }
    }

    /// A serial operator (one process) for the matrix `a`, with the options `opts` (see [`RankOperatorOpts`]).
    pub fn serial<V: ModpValue<F> + 'static>(
        a: CsrMatrix<V>,
        f: F,
        opts: RankOperatorOpts,
    ) -> Result<Self, OperatorError> {
        a.validate()?;
        let on_rows = a.nrows <= a.ncols;
        let par = opts.par;
        Ok(Self::from_products(
            f,
            Box::new(SerialProducts { a, on_rows, par }),
            opts.precond,
            opts.precond_seed,
            opts.width,
        ))
    }

    /// The preconditioner.
    pub fn preconditioner(&self) -> Preconditioner {
        self.precond
    }

    /// Seconds spent in the butterfly network so far.
    pub fn butterfly_seconds(&self) -> f64 {
        self.t_butterfly
    }

    fn network(
        &mut self,
        transpose: bool,
        w: usize,
        x: &mut Vec<F::Elem>,
    ) -> Result<(), OperatorError> {
        let t0 = std::time::Instant::now();
        let bl = blocks(self.m);
        let mut st = stages(self.m);
        if transpose {
            st.reverse();
        }
        let mut out = vec![self.f.zero(); x.len()];
        let mut err = None;
        for s in st {
            // every stage runs on every path: a distributed stage is collective
            if let Err(e) = self
                .prod
                .stage(&self.f, &self.smp, &bl, s, transpose, w, x, &mut out)
            {
                err.get_or_insert(e);
            }
            std::mem::swap(x, &mut out);
        }
        self.t_butterfly += t0.elapsed().as_secs_f64();
        err.map_or(Ok(()), Err)
    }
}

impl<F: PrimeField> DistOperator for RankOperator<F> {
    fn global_len(&self) -> u64 {
        self.m
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl<F: PrimeField> ModpOperator<F> for RankOperator<F> {
    type Error = OperatorError;
    /// **Collective.** The [`MatrixId`](crate::modp::cert::MatrixId) of `A` (partition-independent; field values
    /// hash as canonical residues), with the preconditioner, the side and the operator seed as `params`.
    fn ident(
        &self,
        comm: &mut dyn crate::comm::Comm,
    ) -> Result<Option<super::OperatorIdent>, crate::comm::CommError> {
        let (h, nnz, m, n, on_rows) = self.prod.id_part(&self.f);
        let id = crate::modp::cert::combine_id(comm, m, n, (h, nnz))?;
        Ok(Some(super::OperatorIdent::new(
            id,
            format!(
                "RankOperator precond={:?} side={} precond_seed={}",
                self.precond,
                if on_rows { "rows" } else { "cols" },
                self.seed
            ),
        )))
    }
    fn field(&self) -> &F {
        &self.f
    }
    /// **Collective** (distributed backend). `y = B x`, through the native block product: `x` is column 0 of a
    /// zero block of the native width (the cost of one block product; exact).
    fn apply(&mut self, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), OperatorError> {
        self.apply_block(1, x, y)
    }
    /// **Collective** (distributed backend). Any `b`: in chunks of the native width (`b` smaller than it is padded
    /// with zero columns, `b` larger takes `ceil(b / width)` products in column order); the same result as the
    /// column loop, as the arithmetic is exact. A block of the wrong length is replaced by zeros so that every
    /// collective call is still made, and the `Shape` error is returned afterwards.
    fn apply_block(
        &mut self,
        b: usize,
        x: &[F::Elem],
        y: &mut [F::Elem],
    ) -> Result<(), OperatorError> {
        let f = self.f;
        let nr = (self.range.end - self.range.start) as usize;
        let nl = nr * b;
        let mut first: Option<OperatorError> = None;
        if x.len() != nl || y.len() != nl {
            first = Some(OperatorError::Shape {
                what: if x.len() != nl { "x block" } else { "y block" },
                expected: nl as u64,
                got: if x.len() != nl { x.len() } else { y.len() } as u64,
            });
        }
        if b == 0 {
            return first.map_or(Ok(()), Err);
        }
        let w = if self.width == 0 { b } else { self.width };
        let ok = first.is_none();
        if w == b {
            if ok {
                // straight from x into y
                return self.native(w, x, y);
            }
            // a bad block: zeros in, the result dropped (every collective call is still made)
            let v = vec![f.zero(); nl];
            let mut yy = vec![f.zero(); nl];
            let _ = self.native(w, &v, &mut yy);
            return first.map_or(Ok(()), Err);
        }
        // columns c0..c1 at a time through the native width: v and yy are kept across calls
        let mut v = std::mem::take(&mut self.ws_v);
        let mut yy = std::mem::take(&mut self.ws_y);
        v.resize(nr * w, f.zero());
        yy.resize(nr * w, f.zero());
        let mut c0 = 0;
        while c0 < b {
            let c1 = (c0 + w).min(b);
            let k = c1 - c0;
            for i in 0..nr {
                let vr = &mut v[i * w..(i + 1) * w];
                if ok {
                    vr[..k].copy_from_slice(&x[i * b + c0..i * b + c1]);
                } else {
                    vr[..k].fill(f.zero());
                }
                vr[k..].fill(f.zero());
            }
            match self.native(w, &v, &mut yy) {
                Ok(()) if ok => {
                    for i in 0..nr {
                        y[i * b + c0..i * b + c1].copy_from_slice(&yy[i * w..i * w + k]);
                    }
                }
                Ok(()) => {}
                Err(e) => {
                    first.get_or_insert(e);
                }
            }
            c0 = c1;
        }
        self.ws_v = v;
        self.ws_y = yy;
        first.map_or(Ok(()), Err)
    }
}

impl<F: PrimeField> RankOperator<F> {
    /// One native product `y = B x` of width `w` (the native width, or any `w` when it is 0) on blocks of the right
    /// length. Every stage runs on every path (a distributed stage is collective); the first error is returned after
    /// (`y` is then unspecified). Without the butterfly, `x` is read in place and the result lands in `y`; the other
    /// side's block is a kept workspace, scaled by `D2` inside the product.
    fn native(&mut self, w: usize, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), OperatorError> {
        let f = self.f;
        let nl = x.len();
        let mut first: Option<OperatorError> = None;
        let bfly = self.precond == Preconditioner::Butterfly;
        let mut v = Vec::new();
        if bfly {
            // the network works on an owned block (stages swap buffers)
            v = std::mem::take(&mut self.ws_b);
            v.clear();
            v.extend_from_slice(x);
            if let Err(e) = self.network(true, w, &mut v) {
                first.get_or_insert(e);
            }
        }
        let mut t = std::mem::take(&mut self.ws_t);
        t.resize(self.d2.len() * w, f.zero());
        let vin: &[F::Elem] = if bfly { &v } else { x };
        if let Err(e) = self.prod.out(&f, w, vin, &mut t, &self.d2) {
            first.get_or_insert(e);
        }
        if bfly {
            let mut yy = v;
            yy.resize(nl, f.zero());
            if let Err(e) = self.prod.back(&f, w, &t, &mut yy) {
                first.get_or_insert(e);
            }
            if let Err(e) = self.network(false, w, &mut yy) {
                first.get_or_insert(e);
            }
            // D1 in the pass that writes y
            for ((yr, sr), &di) in y
                .chunks_mut(w.max(1))
                .zip(yy.chunks(w.max(1)))
                .zip(&self.d1)
            {
                for (yv, &sv) in yr.iter_mut().zip(sr) {
                    *yv = f.mul(sv, di);
                }
            }
            self.ws_b = yy;
        } else {
            if let Err(e) = self.prod.back(&f, w, &t, y) {
                first.get_or_insert(e);
            }
            scale_rows(&f, &self.d1, w, y);
        }
        self.ws_t = t;
        first.map_or(Ok(()), Err)
    }
}
